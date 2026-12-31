//! Generated V8 consumer over one Core-owned portable Service occurrence.

use crate::harness::{self, cordis_test};
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableServiceFailure, PortableValueNode, ServiceName,
    ValuePacket,
};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    ForeignPlugin, NativePortableCodecError, NativePortableContextExt, NativePortableService,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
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

struct Provider {
    calls: Arc<AtomicUsize>,
}

impl Plugin for Provider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let calls = Arc::clone(&self.calls);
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
        Ok(())
    }
}

fn prepared_v8(executor: &Arc<V8ActorExecutor>, domain: V8CompatibilityDomainId) -> PreparedPlugin {
    prepared_v8_config(executor, V8GuestConfig::portable_service_consumer(domain))
}

fn prepared_v8_config(executor: &Arc<V8ActorExecutor>, config: V8GuestConfig) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/portable-v8-consumer", Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

fn prepared_v8_provider(
    executor: &Arc<V8ActorExecutor>,
    domain: V8CompatibilityDomainId,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/portable-v8-provider-peer", Arc::clone(executor));
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::portable_service_provider(domain, "peer"),
    )
    .unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_consumer_invokes_the_exact_native_occurrence() {
    let root = Context::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Provider {
        calls: Arc::clone(&calls),
    };
    Plugin::prepare(&provider, ()).unwrap();
    let provider = root
        .spawn(PreparedPlugin::from_input(provider, ()))
        .await
        .unwrap();

    let domain = V8CompatibilityDomainId::new("fixture/portable-v8").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let consumer = root
        .spawn(prepared_v8(&executor, domain.clone()))
        .await
        .unwrap();
    assert_eq!(consumer.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&json!({
            "portable": { "text": "v8!", "bytes": [3, 2, 1] },
            "providerError": {
                "name": "PortableServiceError",
                "kind": "provider",
                "code": "echo/rejected",
                "message": "domain request rejected"
            }
        }))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    consumer.dispose().await.unwrap();

    let (checkpoint_config, checkpoint) =
        V8GuestConfig::portable_service_consumer_checkpoint(domain.clone());
    let root_for_spawn = root.clone();
    let prepared = prepared_v8_config(&executor, checkpoint_config);
    let checkpoint_consumer = tokio::spawn(async move { root_for_spawn.spawn(prepared).await });
    checkpoint.wait_entered().await;
    assert_eq!(calls.load(Ordering::SeqCst), 4);

    provider.dispose().await.unwrap();
    let replacement_calls = Arc::new(AtomicUsize::new(0));
    let replacement = Provider {
        calls: Arc::clone(&replacement_calls),
    };
    Plugin::prepare(&replacement, ()).unwrap();
    let replacement = root
        .spawn(PreparedPlugin::from_input(replacement, ()))
        .await
        .unwrap();

    checkpoint.release();
    let checkpoint_consumer = checkpoint_consumer.await.unwrap().unwrap();
    let expected_stale = json!({
        "name": "PortableServiceError",
        "kind": "staleOccurrence",
        "service": "cordis.test.generated.echo"
    });
    assert!(
        executor
            .snapshot()
            .completed_traces()
            .iter()
            .any(|trace| trace.get("stale") == Some(&expected_stale)),
        "the retained V8 reference must report the original occurrence as stale"
    );
    checkpoint_consumer.dispose().await.unwrap();
    assert_eq!(
        replacement_calls.load(Ordering::SeqCst),
        0,
        "a retained generated reference must never rebind to a replacement occurrence"
    );
    replacement.dispose().await.unwrap();
    assert!(root.runtime_snapshot().services().is_empty());

    let error = root
        .spawn(prepared_v8(&executor, domain))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("service `cordis.test.generated.echo` is unavailable")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(executor.snapshot().live_instances(), 0);

    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}

#[test]
fn generated_binding_matches_the_canonical_contract_digest() {
    let generated = include_str!("../../fixtures/portable/generated-echo.mjs");
    let digest = *GeneratedEcho::contract().schema_sha256();
    assert!(generated.starts_with("// Generated by scripts/generate-portable-echo.mjs."));
    assert!(generated.contains(
        "const requestFields = Object.freeze([[\"text\",\"string\"],[\"suffix\",\"bytes\"]])"
    ));
    assert!(generated.contains(
        "const responseFields = Object.freeze([[\"text\",\"string\"],[\"bytes\",\"bytes\"]])"
    ));
    assert_eq!(
        GeneratedEcho::service_name().as_str(),
        "cordis.test.generated.echo"
    );
    let js_digest = digest
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(",");
    assert!(generated.contains(&format!("schemaSha256: Object.freeze([{js_digest}])")));
}

cordis_test! {
    timeout_ms = 60_000,
    async fn same_v8_domain_refuses_cross_fiber_reentry_without_deadlock() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-v8-same-domain").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let provider = root
        .spawn(prepared_v8_provider(&executor, domain.clone()))
        .await
        .unwrap();
    let consumer = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.spawn(prepared_v8(&executor, domain)),
    )
    .await
    .expect("same-domain V8 invocation must be refused rather than deadlock")
    .unwrap();
    assert_eq!(
        executor.snapshot().last_trace(),
        Some(&json!({
            "invocationError": {
                "name": "PortableServiceError",
                "kind": "executionDomainReentryUnsupported",
                "service": "cordis.test.generated.echo",
                "message": "service `cordis.test.generated.echo` cannot re-enter its serialized execution domain"
            }
        }))
    );

    consumer.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_portable_providers(), 0);
    assert_eq!(terminal.live_portable_invocations(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn distinct_v8_domains_allow_cross_domain_callback_progress() {
    let root = Context::new();
    let provider_domain =
        V8CompatibilityDomainId::new("fixture/portable-v8-provider-domain").unwrap();
    let consumer_domain =
        V8CompatibilityDomainId::new("fixture/portable-v8-consumer-domain").unwrap();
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
    let provider = root
        .spawn(prepared_v8_provider(&provider_executor, provider_domain))
        .await
        .unwrap();
    let consumer = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        root.spawn(prepared_v8(&consumer_executor, consumer_domain)),
    )
    .await
    .expect("distinct V8 domains must make progress independently")
    .unwrap();
    assert_eq!(
        consumer_executor.snapshot().last_trace(),
        Some(&json!({
            "portable": { "text": "v8:peer", "bytes": [3, 2, 1] },
            "providerError": {
                "name": "PortableServiceError",
                "kind": "provider",
                "code": "echo/rejected",
                "message": "domain request rejected by peer"
            }
        }))
    );

    consumer.dispose().await.unwrap();
    provider.dispose().await.unwrap();
    consumer_executor.release_owner_lease().await.unwrap();
    provider_executor.release_owner_lease().await.unwrap();
    for terminal in [consumer_executor.snapshot(), provider_executor.snapshot()] {
        assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
        assert_eq!(terminal.live_instances(), 0);
        assert_eq!(terminal.live_foreign_contexts(), 0);
        assert_eq!(terminal.live_portable_providers(), 0);
        assert_eq!(terminal.live_portable_invocations(), 0);
    }
}
}
