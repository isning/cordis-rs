//! T094: a generated native Rust provider serves a generated V8 consumer
//! through ordinary Loader occurrences and Core's authoritative ServiceStore.

use crate::harness::{self, cordis_test};
use cordis_core::event::{
    ListenerOptions, ListenerRegistration, PortableEventFailure, QueryOutcome, observer_sync,
};
use cordis_core::observation::{ListenerChange, RuntimeObservation};
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableServiceFailure, PortableValueNode, ServiceName,
    ValuePacket,
};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignPlugin, NativePortableCodecError, NativePortableContextExt,
    NativePortableEvent, NativePortableEventContextExt, NativePortableEventError,
    NativePortableNext, NativePortableService,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_package::{PreparedTargetIdentity, TargetFailure};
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

include!("../../fixtures/portable/generated_echo.rs");
include!("../../../cordis-executor/fixtures/portable/generated_lookup.rs");

#[derive(Debug, thiserror::Error)]
enum RustProviderError {
    #[error(transparent)]
    Service(#[from] PortableServiceError),
    #[error(transparent)]
    Event(#[from] NativePortableEventError),
}

struct RustProvider {
    service_calls: Arc<AtomicUsize>,
    event_calls: Arc<AtomicUsize>,
}

impl Plugin for RustProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = RustProviderError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), RustProviderError> {
        let calls = Arc::clone(&self.service_calls);
        let _publication = context.provide_native::<GeneratedEcho, _, _>(move |request| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if request.text == "domain" {
                    return Err(PortableServiceFailure {
                        code: "echo/rejected".into(),
                        message: "domain request rejected".into(),
                        receipt: None,
                        status: None,
                    });
                }
                Ok::<_, PortableServiceFailure>(GeneratedEchoResponse {
                    text: format!("{}!", request.text),
                    bytes: request.suffix.into_iter().rev().collect(),
                })
            }
        })?;
        let event_calls = Arc::clone(&self.event_calls);
        let _query = Lookup::on_query(&context, ListenerOptions::default(), move |value| {
            event_calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok::<_, PortableEventFailure>(Some(format!("native:{value}"))) }
        })?;
        Ok(())
    }
}

fn identity(key: &str, artifact: &[u8], executor: &str) -> PreparedTargetIdentity {
    PreparedTargetIdentity::new(
        key,
        "@cordis/t094-generated-echo",
        None,
        cordis_package::sha256_of(artifact),
        key,
        cordis_package::sha256_of(artifact),
        executor,
        "cordis-portable@1",
        "generated-portable",
        "trusted-host",
    )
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
            other => panic!("T094 Loader member did not reach Disposed: {other:?}"),
        },
        "cleanupFailures": member.cleanup.len()
    })
}

cordis_test! {
    timeout_ms = 60_000,
    async fn load_plan_rust_provider_serves_generated_v8_consumer_through_core() {
    const PROVIDER_KEY: &str = "t094/rust-provider";
    const SERVICE_CONSUMER_KEY: &str = "t094/v8-service-consumer";
    const EVENT_CONSUMER_KEY: &str = "t094/v8-event-consumer";
    let root = Context::new();
    let listener_registered = Arc::new(AtomicUsize::new(0));
    let listener_unregistered = Arc::new(AtomicUsize::new(0));
    let (listener_tx, mut listener_rx) = tokio::sync::mpsc::unbounded_channel();
    let event_name = Lookup::event_name();
    root.observe_runtime(observer_sync({
        let registered = Arc::clone(&listener_registered);
        let unregistered = Arc::clone(&listener_unregistered);
        move |_, record| {
            if let RuntimeObservation::ListenerRegistration { change, event, .. } = record
                && event == event_name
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
    let service_calls = Arc::new(AtomicUsize::new(0));
    let event_calls = Arc::new(AtomicUsize::new(0));
    let replacement_service_calls = Arc::new(AtomicUsize::new(0));
    let replacement_event_calls = Arc::new(AtomicUsize::new(0));
    let provider_resolutions = Arc::new(AtomicUsize::new(0));
    let domain = V8CompatibilityDomainId::new("t094/rust-to-v8").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let (consumer_config, checkpoint) = V8GuestConfig::portable_service_consumer_checkpoint(domain);
    let mut catalog = PreparedTargetCatalogBuilder::new();
    catalog
        .add_ready(
            identity(
                PROVIDER_KEY,
                include_bytes!("../../fixtures/portable/generated_echo.rs"),
                "rust-native",
            ),
            {
                let service_calls = Arc::clone(&service_calls);
                let event_calls = Arc::clone(&event_calls);
                let replacement_service_calls = Arc::clone(&replacement_service_calls);
                let replacement_event_calls = Arc::clone(&replacement_event_calls);
                let resolutions = Arc::clone(&provider_resolutions);
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), PROVIDER_KEY);
                    let ordinal = resolutions.fetch_add(1, Ordering::SeqCst);
                    let (service_calls, event_calls) = if ordinal == 0 {
                        (Arc::clone(&service_calls), Arc::clone(&event_calls))
                    } else {
                        (
                            Arc::clone(&replacement_service_calls),
                            Arc::clone(&replacement_event_calls),
                        )
                    };
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(
                        RustProvider {
                            service_calls,
                            event_calls,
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
                SERVICE_CONSUMER_KEY,
                include_bytes!("../../fixtures/portable/generated-echo.mjs"),
                "v8-actor",
            ),
            {
                let executor = Arc::clone(&executor);
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), SERVICE_CONSUMER_KEY);
                    let plugin = ForeignPlugin::new(
                        "t094/generated-v8-service-consumer",
                        Arc::clone(&executor),
                    );
                    let input = Plugin::prepare(&plugin, consumer_config.clone()).unwrap();
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                }
            },
        )
        .unwrap();
    catalog
        .add_ready(
            identity(
                EVENT_CONSUMER_KEY,
                include_bytes!("../../fixtures/portable/generated-lookup.mjs"),
                "v8-actor",
            ),
            {
                let executor = Arc::clone(&executor);
                let domain = V8CompatibilityDomainId::new("t094/rust-to-v8").unwrap();
                move |request: PluginRequest<'_>| {
                    assert_eq!(request.resolve_key(), EVENT_CONSUMER_KEY);
                    let plugin = ForeignPlugin::new(
                        "t094/generated-v8-event-consumer",
                        Arc::clone(&executor),
                    );
                    let input = Plugin::prepare(
                        &plugin,
                        V8GuestConfig::portable_event_query_consumer(domain.clone()),
                    )
                    .unwrap();
                    Ok::<_, TargetFailure>(PreparedPlugin::from_input(plugin, input))
                }
            },
        )
        .unwrap();
    let catalog = Arc::new(catalog.finish());
    let (provider_plan, provider_id) = one_entry(PROVIDER_KEY);
    let provider_outcome = provider_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        provider_outcome.entry(&provider_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let (event_plan, event_id) = one_entry(EVENT_CONSUMER_KEY);
    let event_outcome = event_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        event_outcome.entry(&event_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let event_trace = executor.snapshot().last_trace().cloned().unwrap();
    assert_eq!(event_trace, json!({ "portableEvent": "native:v8" }));
    assert_eq!(event_calls.load(Ordering::SeqCst), 1);
    let (consumer_plan, consumer_id) = one_entry(SERVICE_CONSUMER_KEY);
    let consumer_root = root.clone();
    let consumer_catalog = Arc::clone(&catalog);
    let consumer_task = tokio::spawn(async move {
        consumer_plan
            .load(&consumer_root, consumer_catalog.as_ref())
            .await
    });
    checkpoint.wait_entered().await;
    assert_eq!(service_calls.load(Ordering::SeqCst), 2);
    let provider_receipt = provider_outcome.shutdown().await;
    assert_eq!(provider_receipt.members.len(), 1);
    let (replacement_plan, replacement_id) = one_entry(PROVIDER_KEY);
    let replacement_outcome = replacement_plan.load(&root, catalog.as_ref()).await;
    assert!(matches!(
        replacement_outcome.entry(&replacement_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    checkpoint.release();
    let consumer_outcome = consumer_task.await.unwrap();
    assert!(matches!(
        consumer_outcome.entry(&consumer_id),
        Some(EntryOutcome::Spawned { .. })
    ));
    let snapshot = executor.snapshot();
    let trace = snapshot
        .completed_traces()
        .iter()
        .find(|trace| {
            trace.get("stale")
                == Some(&json!({
                    "name": "PortableServiceError",
                    "kind": "staleOccurrence",
                    "service": "cordis.test.generated.echo"
                }))
        })
        .expect("the generated V8 consumer reports its retained occurrence as stale");
    assert_eq!(
        trace.get("portable"),
        Some(&json!({ "text": "v8!", "bytes": [3, 2, 1] }))
    );
    assert_eq!(
        trace.get("providerError"),
        Some(&json!({
            "name": "PortableServiceError",
            "kind": "provider",
            "code": "echo/rejected",
            "message": "domain request rejected"
        }))
    );
    assert_eq!(replacement_service_calls.load(Ordering::SeqCst), 0);
    assert_eq!(replacement_event_calls.load(Ordering::SeqCst), 0);
    let event_receipt = event_outcome.shutdown().await;
    let consumer_receipt = consumer_outcome.shutdown().await;
    let replacement_receipt = replacement_outcome.shutdown().await;
    assert_eq!(event_receipt.members.len(), 1);
    assert_eq!(consumer_receipt.members.len(), 1);
    assert_eq!(replacement_receipt.members.len(), 1);
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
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
    .expect("Core publishes every T094 listener transition");
    let registered = listener_registered.load(Ordering::SeqCst);
    let unregistered = listener_unregistered.load(Ordering::SeqCst);
    assert_eq!(registered, 2);
    assert_eq!(unregistered, 2);
    println!(
        "T094_RECEIPT={}",
        json!({
            "ticket": "T094",
            "authority": "core-service-event-stores",
            "eventConsumerArtifactSha256": cordis_package::sha256_of(include_bytes!("../../fixtures/portable/generated-lookup.mjs")).to_hex(),
            "serviceResponse": trace["portable"].clone(),
            "eventQueryResult": event_trace["portableEvent"].clone(),
            "providerError": trace["providerError"].clone(),
            "staleOccurrence": trace["stale"].clone(),
            "loaderShutdowns": [
                shutdown_fact("initial-provider", &provider_receipt),
                shutdown_fact("event-consumer", &event_receipt),
                shutdown_fact("service-consumer", &consumer_receipt),
                shutdown_fact("replacement-provider", &replacement_receipt)
            ],
            "eventStore": {
                "registered": registered,
                "unregistered": unregistered,
                "live": registered - unregistered
            },
            "terminalFibers": runtime.fibers().len(),
            "terminalServices": runtime.services().len(),
            "terminalV8Instances": terminal.live_instances(),
            "terminalV8EventCallbacks": terminal.live_event_callbacks(),
            "terminalV8EventRegistrations": terminal.live_event_registrations(),
            "terminalV8Threads": terminal.unjoined_actor_threads()
        })
    );
}
}

struct PendingRustProvider {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    completed: Arc<AtomicUsize>,
}

impl Plugin for PendingRustProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let _publication = context.provide_native::<GeneratedEcho, _, _>({
            let entered = self.entered.clone();
            let release = self.release.clone();
            let completed = self.completed.clone();
            move |request| {
                let entered = entered.clone();
                let release = release.clone();
                let completed = completed.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(GeneratedEchoResponse {
                        text: request.text,
                        bytes: request.suffix,
                    })
                }
            }
        })?;
        Ok(())
    }
}

cordis_test! {
    timeout_ms = 60_000,
    async fn v8_consumer_cancellation_leaves_admitted_rust_work_owned_by_provider() {
    use cordis_js_exact_prototype::V8ActorPhase;
    use std::time::Duration;
    use tokio::time::timeout;
    let deadline = Duration::from_secs(5);
    let root = Context::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(AtomicUsize::new(0));
    let provider = root
        .spawn(PreparedPlugin::from_input(
            PendingRustProvider {
                entered: entered.clone(),
                release: release.clone(),
                completed: completed.clone(),
            },
            (),
        ))
        .await
        .unwrap();
    let domain = V8CompatibilityDomainId::new("t094/cancel-v8-to-rust").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let consumer = ForeignPlugin::new("cancelling-v8-consumer", executor.clone());
    let (config, checkpoint) = V8GuestConfig::portable_service_consumer_checkpoint(domain);
    let prepared = consumer.prepare(config).unwrap();
    let mut spawning = tokio::spawn({
        let root = root.clone();
        async move {
            root.spawn(PreparedPlugin::from_input(consumer, prepared))
                .await
        }
    });
    tokio::select! {
        ready = timeout(deadline, entered.notified()) => ready.expect("native callback entered"),
        result = &mut spawning => panic!("V8 finished before the Rust callback entered: {result:?}"),
    }
    spawning.abort();
    assert!(spawning.await.unwrap_err().is_cancelled());
    timeout(deadline, async {
        while root.runtime_snapshot().fibers().len() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("V8 consumer retires while the native callback is blocked");
    assert_eq!(provider.state(), FiberState::Active);
    assert_eq!(root.runtime_snapshot().services().len(), 1);
    assert_eq!(completed.load(Ordering::SeqCst), 0);
    release.notify_one();
    timeout(deadline, async {
        while completed.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("original Rust provider completes its admitted callback");
    timeout(deadline, provider.dispose())
        .await
        .unwrap()
        .unwrap();
    timeout(deadline, executor.shutdown())
        .await
        .unwrap()
        .unwrap();
    let terminal = executor.snapshot();
    assert_eq!(
        checkpoint.cancelled_guest_trace(),
        None,
        "the guest resumed from its cancelled portable invocation"
    );
    assert!(terminal.completed_traces().is_empty());
    assert!(!terminal.events().iter().any(|event| matches!(
        event.phase(),
        V8ActorPhase::TaskCompleted | V8ActorPhase::TaskFailed
    )));
    assert_eq!(completed.load(Ordering::SeqCst), 1);
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn cancelled_checkpoint_does_not_resume_portable_service_consumer() {
    use cordis_js_exact_prototype::V8ActorPhase;
    use std::time::Duration;
    use tokio::time::timeout;
    timeout(Duration::from_secs(10), async {
        let root = Context::new();
        let service_calls = Arc::new(AtomicUsize::new(0));
        let provider = root
            .spawn(PreparedPlugin::from_input(
                RustProvider {
                    service_calls: service_calls.clone(),
                    event_calls: Arc::new(AtomicUsize::new(0)),
                },
                (),
            ))
            .await
            .unwrap();
        let domain = V8CompatibilityDomainId::new("t094/cancel-service-checkpoint").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
            )
            .unwrap(),
        );
        let consumer = ForeignPlugin::new("checkpoint-v8-consumer", executor.clone());
        let (config, checkpoint) = V8GuestConfig::portable_service_consumer_checkpoint(domain);
        let prepared = consumer.prepare(config).unwrap();
        let spawning = tokio::spawn({
            let root = root.clone();
            async move {
                root.spawn(PreparedPlugin::from_input(consumer, prepared))
                    .await
            }
        });
        checkpoint.wait_entered().await;
        assert_eq!(service_calls.load(Ordering::SeqCst), 2);
        provider.dispose().await.unwrap();
        spawning.abort();
        let cancelled = spawning.await.unwrap_err().is_cancelled();
        checkpoint.release();
        assert!(cancelled);
        executor.shutdown().await.unwrap();
        let terminal = executor.snapshot();
        assert!(
            terminal.completed_traces().is_empty(),
            "cancelled guest published a trace: {:?}",
            terminal.completed_traces()
        );
        assert!(!terminal.events().iter().any(|event| matches!(
            event.phase(),
            V8ActorPhase::TaskCompleted | V8ActorPhase::TaskFailed
        )));
        assert_eq!(service_calls.load(Ordering::SeqCst), 2);
        assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
        assert_eq!(terminal.live_instances(), 0);
        assert_eq!(terminal.live_foreign_contexts(), 0);
        assert_eq!(terminal.unjoined_actor_threads(), 0);
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
        assert!(root.runtime_snapshot().services().is_empty());
    })
    .await
    .expect("checkpoint cancellation and retirement complete");
}
}
