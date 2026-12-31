
pub(crate) async fn verify_around_matrix(
    matrix: AroundMatrix,
    root: &Context,
    outcome: &LoadOutcome,
) {
    let AroundMatrix {
        js,
        js_provider,
        js_consumer,
        rows,
    } = matrix;
    let js_provider = spawned(outcome, &js_provider);
    assert_eq!(js_provider.state(), FiberState::Active);
    assert_eq!(spawned(outcome, &js_consumer).state(), FiberState::Active);
    assert_eq!(js.snapshot().live_service_values(), 1);
    let snapshot = root.runtime_snapshot();
    let local_publication = snapshot
        .services()
        .iter()
        .find(|service| service.service() == "fixture.shared-object")
        .expect("the unchanged JS provider published into this Runtime");
    assert_eq!(local_publication.provider(), &js_provider.id());
    assert!(local_publication.visible());
    let official: Value = serde_json::from_str(include_str!("../../../../cordis-js-exact-prototype/artifacts/official-service-object-identity.json"))
    .unwrap();
    assert_eq!(
        official["cordis"]["commit"],
        "911b19dc13d7c48475ac015682be4d6677d31491"
    );
    assert_eq!(
        js.snapshot().completed_traces(),
        &official["checkpoints"].as_array().unwrap()[..2]
    );
    for (id, provider, consumer, output) in &rows {
        assert_eq!(spawned(outcome, id).state(), FiberState::Active);
        assert_eq!(
            output
                .lock()
                .as_ref()
                .map(|receipt| receipt.success.as_str()),
            Some(expected_around(*provider, *consumer).as_str())
        );
        let output = output.lock();
        let receipt = output.as_ref().unwrap();
        let (kind, code, message) = around_failure(*provider, *consumer);
        assert_eq!(receipt.failure.kind, kind);
        assert_eq!(receipt.failure.diagnostic, format!("{code}: {message}"));
        assert_eq!(receipt.failure.code, code);
        assert_eq!(receipt.failure.message, message);
        assert_eq!(receipt.failure.receipt, receipt.provider_id);
        assert!(receipt.next_already_used);
        assert_ne!(receipt.provider_id, receipt.replacement_provider_id);
        assert!(receipt.old_control_stale);
        assert!(receipt.replacement_healthy);
        assert_eq!(
            receipt.codec_failure.receipt,
            receipt.replacement_provider_id
        );
        assert_eq!(
            receipt.codec_failure.kind,
            match consumer {
                Language::Rust | Language::Wasm => "ReturnedError",
                Language::JavaScript => "listenerDomain",
            }
        );
        assert_eq!(
            receipt.codec_failure.code.as_deref(),
            Some("lookup/invalid-output")
        );
        assert_eq!(
            receipt.codec_failure.message.as_deref(),
            Some("output violates the generated schema")
        );
        assert_eq!(
            receipt.panic_failure.receipt,
            receipt.replacement_provider_id
        );
        assert_eq!(
            receipt.panic_failure.kind,
            match consumer {
                Language::JavaScript => "listenerPanic",
                Language::Rust | Language::Wasm => "Panic",
            },
            "panic classification for {provider:?}->{consumer:?}"
        );
        assert!(receipt.panic_failure.code.is_none());
        if let Some(message) = &receipt.panic_failure.message {
            assert!(!message.is_empty());
        }
        assert!(receipt.panic_failure.diagnostic.contains(match provider {
            Language::Rust => "native Around provider panic",
            Language::JavaScript => "V8 Around provider panic",
            Language::Wasm => "wasm trap",
        }));
    }
    for (id, ..) in rows.iter().rev() {
        spawned(outcome, id).dispose().await.unwrap();
    }
    spawned(outcome, &js_consumer).dispose().await.unwrap();
    js_provider.dispose().await.unwrap();
    js.release_owner_lease().await.unwrap();
    assert_v8_zero(&js);
    assert_eq!(js.snapshot().live_service_values(), 0);
    assert_eq!(js.snapshot().live_domain_leases(), 0);
}

/// Reentry facade helpers.
pub mod reentry_facade {
    use cordis_core::Context;
    use cordis_core::service::{PortableContract, PortableValueNode, ServiceName, ValuePacket};
    use cordis_executor::{
        NativePortableCodecError, NativePortableContextExt, NativePortableService,
    };

    fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
        NativePortableCodecError {
            code: code.into(),
            message: message.into(),
        }
    }

    include!("../../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

    pub(crate) async fn assert_echo(root: &Context) {
        let reference = root.try_native::<GeneratedEcho>().unwrap();
        assert_eq!(
            reference
                .invoke(GeneratedEchoRequest {
                    text: "combined".into(),
                    suffix: vec![1, 2, 3],
                })
                .await
                .unwrap(),
            GeneratedEchoResponse {
                text: "combined:local-1".into(),
                bytes: vec![3, 2, 1]
            },
        );
    }
}
