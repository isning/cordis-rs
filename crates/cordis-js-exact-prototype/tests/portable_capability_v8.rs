//! Generated V8 adapter over Core-owned move-only portable capabilities.

use cordis_core::__internal::capture_foreign_context;
#[cfg(feature = "test-support")]
use cordis_core::service::{PortableContract, PortableValueNode, ServiceName, ValuePacket};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
#[cfg(feature = "test-support")]
use cordis_executor::{NativePortableCodecError, NativePortableContextExt, NativePortableService};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use serde_json::json;
use std::sync::Arc;

#[cfg(feature = "test-support")]
fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

#[cfg(feature = "test-support")]
include!("../fixtures/portable/generated_echo.rs");

#[cfg(feature = "test-support")]
struct CapabilityTrigger;
#[cfg(feature = "test-support")]
impl NativePortableService for CapabilityTrigger {
    type Request = GeneratedEchoRequest;
    type Response = GeneratedEchoResponse;
    fn service_name() -> ServiceName {
        ServiceName::new("cordis.test.generated.capability-trigger")
    }
    fn contract() -> PortableContract {
        GeneratedEcho::contract()
    }
    fn encode_request(value: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        GeneratedEcho::encode_request(value)
    }
    fn decode_request(value: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        GeneratedEcho::decode_request(value)
    }
    fn encode_response(value: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        GeneratedEcho::encode_response(value)
    }
    fn decode_response(value: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        GeneratedEcho::decode_response(value)
    }
}

#[cfg(feature = "test-support")]
fn matrix_v8(
    executor: &Arc<V8ActorExecutor>,
    id: &'static str,
    config: V8GuestConfig,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(id, Arc::clone(executor));
    let input = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

#[cfg(feature = "test-support")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matrix_source_transfers_into_retaining_provider_and_completes_after_trigger() {
    let root = Context::new();
    let provider_domain = V8CompatibilityDomainId::new("matrix-retained-provider").unwrap();
    let provider_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            provider_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let provider = root
        .spawn(matrix_v8(
            &provider_executor,
            "matrix-retained-provider",
            V8GuestConfig::portable_capability_matrix_provider(provider_domain),
        ))
        .await
        .unwrap();
    let source_domain = V8CompatibilityDomainId::new("matrix-retained-source").unwrap();
    let source_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            source_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let source = root
        .spawn(matrix_v8(
            &source_executor,
            "matrix-retained-source",
            V8GuestConfig::portable_capability_matrix_source(source_domain, "standalone-v8-source"),
        ))
        .await
        .unwrap();

    let trigger = root
        .try_native::<CapabilityTrigger>()
        .unwrap()
        .invoke(GeneratedEchoRequest {
            text: "trigger".into(),
            suffix: vec![3, 2, 1],
        })
        .await
        .unwrap();
    assert_eq!(
        trigger,
        GeneratedEchoResponse {
            text: "trigger:stream:v8-provider:true".into(),
            bytes: vec![3, 2, 1],
        }
    );
    assert_eq!(
        provider_executor.snapshot().last_trace().unwrap()["portableCapabilityTypedRefusals"],
        json!({
            "portableCapabilityTypedRefusals": {
                "crossPairRejected": true,
                "missingPairRejected": true
            }
        })["portableCapabilityTypedRefusals"]
    );

    source.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    source_executor.release_owner_lease().await.unwrap();
    provider_executor.release_owner_lease().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

fn prepared(executor: &Arc<V8ActorExecutor>, domain: V8CompatibilityDomainId) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/portable-capability-v8", Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, V8GuestConfig::portable_capability(domain)).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn retained(executor: &Arc<V8ActorExecutor>, domain: V8CompatibilityDomainId) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/portable-capability-retained", Arc::clone(executor));
    let definition =
        Plugin::prepare(&plugin, V8GuestConfig::portable_capability_retained(domain)).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn call_provider(
    executor: &Arc<V8ActorExecutor>,
    domain: V8CompatibilityDomainId,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(
        "fixture/portable-capability-call-provider",
        Arc::clone(executor),
    );
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_capability_call_provider(domain),
    )
    .unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn call_consumer(
    executor: &Arc<V8ActorExecutor>,
    domain: V8CompatibilityDomainId,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(
        "fixture/portable-capability-call-consumer",
        Arc::clone(executor),
    );
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_capability_call_consumer(domain),
    )
    .unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn call_source(executor: &Arc<V8ActorExecutor>, domain: V8CompatibilityDomainId) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(
        "fixture/portable-capability-call-source",
        Arc::clone(executor),
    );
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_capability_call_source(domain),
    )
    .unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_actor_capability_recursion_is_rejected_before_callback_work() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-capability-v8").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );

    let failure = root.spawn(prepared(&executor, domain)).await.unwrap_err();
    assert!(
        format!("{failure:?}")
            .contains("the portable capability cannot re-enter its serialized provider generation")
    );
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );

    assert_eq!(executor.snapshot().live_instances(), 0);
    assert!(root.runtime_snapshot().services().is_empty());

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_domain_reports_actor_local_representations_for_two_runtimes() {
    let first_root = Context::new();
    let second_root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-capability-two-runtimes").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );

    let first = first_root
        .spawn(retained(&executor, domain.clone()))
        .await
        .unwrap();
    let second = second_root
        .spawn(retained(&executor, domain))
        .await
        .unwrap();
    let active = executor.snapshot();
    assert_eq!(active.live_instances(), 2);
    assert_eq!(active.live_capability_owned(), 2);
    assert_eq!(active.live_portable_providers(), 2);

    first.dispose().await.unwrap();
    second.dispose().await.unwrap();
    let drained = executor.snapshot();
    assert_eq!(drained.live_capability_owned(), 0);
    assert_eq!(drained.live_portable_providers(), 0);
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capability_call_crosses_two_v8_actors_with_core_owned_transfer_and_credit() {
    let root = Context::new();
    let provider_domain =
        V8CompatibilityDomainId::new("fixture/portable-capability-call-provider").unwrap();
    let consumer_domain =
        V8CompatibilityDomainId::new("fixture/portable-capability-call-consumer").unwrap();
    let source_domain =
        V8CompatibilityDomainId::new("fixture/portable-capability-call-source").unwrap();
    let provider_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            provider_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let consumer_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            consumer_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let source_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            source_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );

    let provider = root
        .spawn(call_provider(&provider_executor, provider_domain))
        .await
        .unwrap();
    let source = root
        .spawn(call_source(&source_executor, source_domain))
        .await
        .unwrap();
    let consumer = root
        .spawn(call_consumer(&consumer_executor, consumer_domain))
        .await
        .unwrap();
    assert_eq!(consumer.state(), FiberState::Active);
    assert_eq!(
        consumer_executor.snapshot().last_trace(),
        Some(&json!({
            "portableCapabilityCall": {
                "response": {
                    "text": "capability:stream:v8-provider:true",
                    "bytes": [1, 2, 3]
                },
                "resources": {
                    "resources": 0,
                    "operations": 0,
                    "streams": 0,
                    "streamItems": 0,
                    "streamCredits": 0,
                    "waitingSenders": 0,
                    "adapterProviders": 0
                }
            }
        }))
    );
    assert_eq!(consumer_executor.snapshot().live_capability_owned(), 0);
    assert_eq!(consumer_executor.snapshot().live_capability_senders(), 0);
    assert_eq!(consumer_executor.snapshot().live_capability_receivers(), 0);
    assert_eq!(provider_executor.snapshot().live_capability_owned(), 0);
    assert_eq!(provider_executor.snapshot().live_capability_senders(), 0);
    assert_eq!(provider_executor.snapshot().live_capability_receivers(), 0);
    assert_eq!(
        source_executor.snapshot().last_trace(),
        Some(&json!({
            "portableCapabilityCycleSource": { "callbackCount": 1 }
        }))
    );

    consumer.dispose().await.unwrap();
    source.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
    consumer_executor.release_owner_lease().await.unwrap();
    source_executor.release_owner_lease().await.unwrap();
    provider_executor.release_owner_lease().await.unwrap();
    assert_eq!(
        consumer_executor.snapshot().terminal(),
        V8ActorTerminal::Closed
    );
    assert_eq!(
        source_executor.snapshot().terminal(),
        V8ActorTerminal::Closed
    );
    assert_eq!(
        provider_executor.snapshot().terminal(),
        V8ActorTerminal::Closed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn callback_failures_return_exact_receipts_and_outer_turn_recovers() {
    let root = Context::new();
    let provider_domain = V8CompatibilityDomainId::new("fixture/t129-error-provider").unwrap();
    let source_domain = V8CompatibilityDomainId::new("fixture/t129-error-source").unwrap();
    let provider_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            provider_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let source_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            source_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let provider = root
        .spawn(call_provider(&provider_executor, provider_domain))
        .await
        .unwrap();
    let source = root
        .spawn(call_source(&source_executor, source_domain))
        .await
        .unwrap();

    for (request, expected) in [
        (
            "domain-error",
            serde_json::json!({
                "code": "fixture/callback-domain",
                "message": "fixture callback domain failure",
                "receipt": { "invocation": "2", "provider": "2", "reference": null },
            }),
        ),
        (
            "callback-throw",
            serde_json::json!({
                "code": "portable/js-provider",
                "message": "fixture callback throw",
                "receipt": { "invocation": "4", "provider": "3", "reference": null },
            }),
        ),
        (
            "codec-error",
            serde_json::json!({
                "code": "portable/js-provider",
                "message": "portable value packet contains an invalid reference",
                "receipt": { "invocation": "3", "provider": null, "reference": "6" },
            }),
        ),
    ] {
        let domain = V8CompatibilityDomainId::new(format!("fixture/t129-error-{request}")).unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
            )
            .unwrap(),
        );
        let plugin = ForeignPlugin::new("fixture/t129-error-consumer", Arc::clone(&executor));
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::portable_capability_call_failure(domain, request),
        )
        .unwrap();
        root.spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap_err();
        let snapshot = executor.snapshot();
        let failure = &snapshot.last_trace().unwrap()["portableCapabilityCallError"];
        assert_eq!(failure, &expected);
        executor.release_owner_lease().await.unwrap();
    }

    let healthy_domain = V8CompatibilityDomainId::new("fixture/t129-error-healthy").unwrap();
    let healthy_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            healthy_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let healthy = root
        .spawn(call_consumer(&healthy_executor, healthy_domain))
        .await
        .unwrap();
    healthy.dispose().await.unwrap();
    healthy_executor.release_owner_lease().await.unwrap();
    source.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    source_executor.release_owner_lease().await.unwrap();
    provider_executor.release_owner_lease().await.unwrap();
    assert_eq!(
        capture_foreign_context(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        Default::default()
    );
}
