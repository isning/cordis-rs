//! Generated V8 provider over one Core-owned portable Service occurrence.

use crate::harness::{self, cordis_test};
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableServiceFailure, PortableValueNode, ServiceName,
    ValuePacket,
};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    ForeignPlugin, NativePortableCallError, NativePortableCodecError, NativePortableContextExt,
    NativePortableService, NativePortableServiceRef,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../fixtures/portable/generated_echo.rs");

struct Consumer {
    reference: Arc<Mutex<Option<NativePortableServiceRef<GeneratedEcho>>>>,
}

impl Plugin for Consumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        *self.reference.lock() = Some(context.try_native::<GeneratedEcho>()?);
        Ok(())
    }
}

fn prepared_v8_provider(
    executor: &Arc<V8ActorExecutor>,
    domain: V8CompatibilityDomainId,
    label: &'static str,
) -> PreparedPlugin {
    prepared_v8_provider_config(
        executor,
        V8GuestConfig::portable_service_provider(domain, label),
    )
}

fn prepared_v8_provider_config(
    executor: &Arc<V8ActorExecutor>,
    config: V8GuestConfig,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new("fixture/portable-v8-provider", Arc::clone(executor));
    let definition = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, definition)
}

cordis_test! {
    timeout_ms = 60_000,
    async fn generated_v8_provider_serves_the_exact_native_consumer_occurrence() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-v8-provider").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );

    let provider = root
        .spawn(prepared_v8_provider(&executor, domain.clone(), "first"))
        .await
        .unwrap();
    assert_eq!(provider.state(), FiberState::Active);
    assert_eq!(executor.snapshot().live_portable_providers(), 1);

    let retained = Arc::new(Mutex::new(None));
    let consumer = Consumer {
        reference: Arc::clone(&retained),
    };
    let consumer = root
        .spawn(PreparedPlugin::from_input(consumer, ()))
        .await
        .unwrap();
    let reference = retained.lock().take().unwrap();
    assert_eq!(
        reference
            .invoke(GeneratedEchoRequest {
                text: "rust".into(),
                suffix: vec![1, 2, 3]
            })
            .await
            .unwrap(),
        GeneratedEchoResponse {
            text: "rust:first".into(),
            bytes: vec![3, 2, 1]
        },
    );
    for index in 0..64 {
        assert_eq!(
            reference
                .invoke(GeneratedEchoRequest {
                    text: format!("many-{index}"),
                    suffix: vec![index],
                })
                .await
                .unwrap(),
            GeneratedEchoResponse {
                text: format!("many-{index}:first"),
                bytes: vec![index],
            }
        );
        assert_eq!(executor.snapshot().live_portable_invocations(), 0);
        assert_eq!(executor.snapshot().live_portable_providers(), 1);
    }
    assert_eq!(
        reference
            .invoke(GeneratedEchoRequest {
                text: "domain".into(),
                suffix: vec![]
            })
            .await,
        Err(NativePortableCallError::Core(
            PortableServiceError::Provider(PortableServiceFailure {
                code: "echo/rejected".into(),
                message: "domain request rejected by first".into(),
                receipt: None,
                status: None,
            })
        )),
    );

    provider.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_portable_providers(), 0);
    let replacement = root
        .spawn(prepared_v8_provider(&executor, domain, "replacement"))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().live_portable_providers(), 1);
    assert!(matches!(
        reference
            .invoke(GeneratedEchoRequest {
                text: "stale".into(),
                suffix: vec![]
            })
            .await,
        Err(NativePortableCallError::Core(
            PortableServiceError::StaleOccurrence { .. }
        ))
    ));

    consumer.dispose().await.unwrap();
    replacement.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_portable_providers(), 0);
    assert!(root.runtime_snapshot().services().is_empty());
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn provider_disposal_waits_for_the_actor_callback_to_finish() {
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-v8-provider-cancel").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let (config, checkpoint) =
        V8GuestConfig::portable_service_provider_checkpoint(domain, "blocked");
    let provider = root
        .spawn(prepared_v8_provider_config(&executor, config))
        .await
        .unwrap();

    let retained = Arc::new(Mutex::new(None));
    let consumer = Consumer {
        reference: Arc::clone(&retained),
    };
    let consumer = root
        .spawn(PreparedPlugin::from_input(consumer, ()))
        .await
        .unwrap();
    let reference = retained.lock().take().unwrap();
    let invocation = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "cancel".into(),
                suffix: vec![],
            })
            .await
    });
    checkpoint.wait_entered().await;

    let mut disposal = std::pin::pin!(provider.dispose());
    assert!(
        futures::poll!(&mut disposal).is_pending(),
        "provider terminal barrier crossed while its V8 callback was still actor-resident"
    );

    checkpoint.release();
    checkpoint.wait_cleaned().await;
    let _ = invocation.await.unwrap();
    disposal.await.unwrap();
    assert_eq!(executor.snapshot().live_portable_providers(), 0);
    consumer.dispose().await.unwrap();
    assert!(root.runtime_snapshot().services().is_empty());

    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}
}

#[cfg(feature = "test-support")]
cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_joins_a_pending_provider_turn() {
    use std::time::Duration;

    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-interrupted-provider").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let (config, checkpoint) =
        V8GuestConfig::portable_service_provider_checkpoint(domain, "pending-provider");
    let provider = root
        .spawn(prepared_v8_provider_config(&executor, config))
        .await
        .unwrap();
    let reference = root.try_native::<GeneratedEcho>().unwrap();
    let invoking = tokio::spawn(async move {
        reference
            .invoke(GeneratedEchoRequest {
                text: "pending".into(),
                suffix: vec![],
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), checkpoint.wait_entered())
        .await
        .expect("provider reached the pending Promise");
    assert!(!invoking.is_finished());

    tokio::time::timeout(Duration::from_secs(5), executor.interrupt())
        .await
        .expect("hard interrupt must wake an idle provider turn")
        .unwrap();
    assert!(invoking.await.unwrap().is_err());
    assert_eq!(provider.state(), FiberState::Disposed);
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(terminal.live_portable_invocations(), 0);
    assert_eq!(terminal.live_portable_providers(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    assert!(root.runtime_snapshot().services().is_empty());
}
}

#[cfg(feature = "test-support")]
cordis_test! {
    timeout_ms = 60_000,
    async fn disposing_provider_cancels_an_admitted_pending_promise() {
    use std::time::Duration;

    let root = Context::new();
    let peer_root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-pending-provider").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let (config, checkpoint) =
        V8GuestConfig::portable_service_provider_checkpoint(domain.clone(), "pending-provider");
    let provider = root
        .spawn(prepared_v8_provider_config(&executor, config))
        .await
        .unwrap();
    let peer = peer_root
        .spawn(prepared_v8_provider(&executor, domain, "healthy"))
        .await
        .unwrap();
    let reference = root.try_native::<GeneratedEcho>().unwrap();
    let peer_reference = peer_root.try_native::<GeneratedEcho>().unwrap();
    let request = |text: &str| GeneratedEchoRequest {
        text: text.into(),
        suffix: vec![],
    };
    let invoking = tokio::spawn(async move { reference.invoke(request("pending")).await });
    tokio::time::timeout(Duration::from_secs(5), checkpoint.wait_entered())
        .await
        .unwrap();
    assert_eq!(executor.snapshot().live_portable_invocations(), 1);
    assert!(!invoking.is_finished());

    tokio::time::timeout(Duration::from_secs(5), provider.dispose())
        .await
        .expect("Fiber disposal joins the pending Service invocation")
        .unwrap();
    assert!(matches!(
        invoking.await.unwrap(),
        Err(NativePortableCallError::Core(
            PortableServiceError::StaleOccurrence { .. }
        ))
    ));
    assert!(root.runtime_snapshot().services().is_empty());
    let remaining = executor.snapshot();
    assert_eq!(remaining.live_portable_invocations(), 0);
    assert_eq!(remaining.live_portable_providers(), 1);
    assert_eq!(remaining.live_instances(), 1);
    assert_eq!(remaining.live_generation_handles(), 1);
    assert_eq!(peer.state(), FiberState::Active);
    assert_eq!(
        peer_reference.invoke(request("peer")).await.unwrap().text,
        "peer:healthy"
    );
    assert!(matches!(
        peer_reference.invoke(request("domain")).await,
        Err(NativePortableCallError::Core(PortableServiceError::Provider(failure)))
            if failure.code == "echo/rejected"
    ));

    peer.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_foreign_contexts(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_portable_providers(), 0);
    assert_eq!(terminal.live_portable_invocations(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}

#[cfg(feature = "test-support")]
cordis_test! {
    timeout_ms = 60_000,
    async fn disposing_parked_provider_preserves_the_pending_nested_peer() {
    use std::time::Duration;

    let deadline = Duration::from_secs(5);
    let root = Context::new();
    let peer_root = Context::new();
    let domain = V8CompatibilityDomainId::new("fixture/portable-parked-provider").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let (config, outer_entered) =
        V8GuestConfig::portable_service_provider_checkpoint(domain.clone(), "pending-provider");
    let provider = root
        .spawn(prepared_v8_provider_config(&executor, config))
        .await
        .unwrap();
    let peer = peer_root
        .spawn(prepared_v8_provider(
            &executor,
            domain,
            "releasable-provider",
        ))
        .await
        .unwrap();
    let outer_ref = root.try_native::<GeneratedEcho>().unwrap();
    let peer_ref = peer_root.try_native::<GeneratedEcho>().unwrap();
    let request = |text: &str| GeneratedEchoRequest {
        text: text.into(),
        suffix: vec![1, 2],
    };
    let outer = tokio::spawn(async move { outer_ref.invoke(request("outer")).await });
    tokio::time::timeout(deadline, outer_entered.wait_entered())
        .await
        .unwrap();
    let nested = executor.block_next_parked_callback();
    let nested_call = tokio::spawn(async move { peer_ref.invoke(request("nested")).await });
    tokio::time::timeout(deadline, nested.wait_entered())
        .await
        .expect("peer must enter while outer is parked");
    assert_eq!(executor.snapshot().live_portable_invocations(), 2);

    let disposal = tokio::time::timeout(deadline, provider.dispose()).await;
    let pending_after_disposal = !nested_call.is_finished();
    let after_disposal = executor.snapshot();
    // Release even on timeout so the negative control can drain the actor.
    nested.release();
    let nested_reply = tokio::time::timeout(deadline, nested_call).await.unwrap();
    disposal
        .expect("outer disposal must finish while the nested peer is still pending")
        .unwrap();
    assert!(pending_after_disposal);
    assert_eq!(after_disposal.live_portable_invocations(), 1);
    assert_eq!(after_disposal.live_portable_providers(), 1);
    assert_eq!(after_disposal.live_instances(), 1);
    assert_eq!(peer.state(), FiberState::Active);
    assert!(matches!(
        outer.await.unwrap(),
        Err(NativePortableCallError::Core(
            PortableServiceError::StaleOccurrence { .. }
        ))
    ));
    let nested_reply = nested_reply.unwrap().unwrap();
    assert_eq!(nested_reply.text, "nested:releasable-provider");
    assert_eq!(nested_reply.bytes, vec![2, 1]);

    let peer_ref = peer_root.try_native::<GeneratedEcho>().unwrap();
    assert!(matches!(
        peer_ref.invoke(request("domain")).await,
        Err(NativePortableCallError::Core(PortableServiceError::Provider(failure)))
            if failure.code == "echo/rejected"
    ));
    peer.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_portable_invocations(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
}
