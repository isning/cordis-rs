//! Two unchanged JS plugins exercise synchronous reentry with and without a portable facade.

pub mod reentry {
    use crate::harness::{self, cordis_test};
    use cordis_core::service::{
        PortableContract, PortableServiceError, PortableServiceFailure, PortableValueNode,
        ServiceName, ValuePacket,
    };
    use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
    use cordis_executor::{
        ForeignPlugin, NativePortableCallError, NativePortableCodecError, NativePortableContextExt,
        NativePortableService, NativePortableServiceRef,
    };
    use cordis_js_exact_prototype::{
        V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
    };
    use serde_json::Value;
    use std::sync::Arc;

    fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
        NativePortableCodecError {
            code: code.into(),
            message: message.into(),
        }
    }

    include!("../../fixtures/portable/generated_echo.rs");

    fn prepared(
        executor: &Arc<V8ActorExecutor>,
        config: V8GuestConfig,
        name: &str,
    ) -> PreparedPlugin {
        let plugin = ForeignPlugin::new(name, Arc::clone(executor)).with_inject(config.inject());
        let definition = Plugin::prepare(&plugin, config).unwrap();
        PreparedPlugin::from_input(plugin, definition)
    }

    fn echo(text: &str) -> GeneratedEchoRequest {
        GeneratedEchoRequest {
            text: text.into(),
            suffix: vec![1, 2, 3],
        }
    }

    cordis_test! {
        timeout_ms = 60_000,
        async fn unchanged_local_plugins_match_official_with_and_without_generated_facade() {
            let official: Value =
                serde_json::from_str(include_str!("../../artifacts/official-service-reentry.json"))
                    .unwrap();
            assert_eq!(
                official["cordis"]["commit"],
                "911b19dc13d7c48475ac015682be4d6677d31491"
            );

            for portable in [false, true] {
                let root = Context::new();
                let domain = V8CompatibilityDomainId::new("fixture/service-reentry").unwrap();
                let executor = Arc::new(
                    V8ActorExecutor::start_compatibility_domain(
                        domain.clone(),
                        cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
                    )
                    .unwrap(),
                );
                let mut retired: Option<NativePortableServiceRef<GeneratedEcho>> = None;
                for revision in 1..=2 {
                    let provider = root
                        .spawn(prepared(
                            &executor,
                            V8GuestConfig::service_reentry_provider(domain.clone(), portable),
                            "fixture/reentry-provider",
                        ))
                        .await
                        .unwrap();
                    assert_eq!(provider.state(), FiberState::Active);
                    let consumer = root
                        .spawn(prepared(
                            &executor,
                            V8GuestConfig::service_reentry_consumer(domain.clone()),
                            "fixture/reentry-consumer",
                        ))
                        .await
                        .unwrap();
                    assert_eq!(consumer.state(), FiberState::Active);
                    assert_eq!(
                        root.runtime_snapshot().services().len(),
                        1 + usize::from(portable)
                    );
                    assert_eq!(executor.snapshot().live_service_values(), 1);
                    assert_eq!(executor.snapshot().live_event_registrations(), 2);
                    assert_eq!(executor.snapshot().live_dispatch_sessions(), 0);
                    assert_eq!(
                        executor.snapshot().live_portable_providers(),
                        usize::from(portable)
                    );

                    if portable {
                        if let Some(old) = retired.take() {
                            assert!(matches!(
                                old.invoke(echo("stale")).await,
                                Err(NativePortableCallError::Core(
                                    PortableServiceError::StaleOccurrence { .. }
                                ))
                            ));
                        }
                        let reference = root.try_native::<GeneratedEcho>().unwrap();
                        let raw_context =
                            cordis_core::__internal::capture_foreign_context(&root).unwrap();
                        let contract = GeneratedEcho::contract();
                        let mismatch = PortableContract::new(
                            contract.namespace(),
                            contract.package(),
                            contract.interface(),
                            contract.version(),
                            [0; 32],
                        )
                        .unwrap();
                        assert!(matches!(
                            raw_context.try_portable(&GeneratedEcho::service_name(), &mismatch),
                            Err(PortableServiceError::ContractMismatch { .. })
                        ));
                        assert_eq!(
                            reference.invoke(echo("rust")).await.unwrap(),
                            GeneratedEchoResponse {
                                text: format!("rust:local-{revision}"),
                                bytes: vec![3, 2, 1]
                            }
                        );
                        assert_eq!(
                            reference.invoke(echo("domain")).await,
                            Err(NativePortableCallError::Core(
                                PortableServiceError::Provider(PortableServiceFailure {
                                    code: "echo/rejected".into(),
                                    message: "local provider rejected the request".into(),
                                    receipt: None,
                                    status: None,
                                })
                            ))
                        );
                        retired = Some(reference);
                    } else {
                        assert!(root.try_native::<GeneratedEcho>().is_err());
                    }

                    consumer.dispose().await.unwrap();
                    assert_eq!(executor.snapshot().live_event_callbacks(), 1);
                    provider.dispose().await.unwrap();
                    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
                    assert!(root.runtime_snapshot().services().is_empty());
                    let live = executor.snapshot();
                    assert_eq!(live.live_instances(), 0);
                    assert_eq!(live.live_foreign_contexts(), 0);
                    assert_eq!(live.live_function_effects(), 0);
                    assert_eq!(live.live_event_callbacks(), 0);
                    assert_eq!(live.live_event_registrations(), 0);
                    assert_eq!(live.live_service_values(), 0);
                    assert_eq!(live.live_portable_providers(), 0);
                    assert_eq!(live.live_portable_invocations(), 0);
                }
                assert_eq!(
                    executor.snapshot().completed_traces(),
                    official["checkpoints"].as_array().unwrap()
                );
                executor.release_owner_lease().await.unwrap();
                let terminal = executor.snapshot();
                assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
                assert_eq!(terminal.live_domains(), 0);
                assert_eq!(terminal.live_domain_leases(), 0);
                assert_eq!(terminal.live_generation_handles(), 0);
                assert_eq!(terminal.live_context_handles(), 0);
                assert_eq!(terminal.live_dispatch_sessions(), 0);
                assert_eq!(terminal.live_isolate_handles(), 0);
                assert_eq!(terminal.unjoined_actor_threads(), 0);
            }
        }
    }
}
