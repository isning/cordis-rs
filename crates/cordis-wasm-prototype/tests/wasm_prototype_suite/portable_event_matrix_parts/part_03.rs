impl Plugin for AroundCell {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let provider = self.provider_fiber.lock().clone().unwrap();
        let consumer = self.consumer_fiber.lock().clone().unwrap();
        let (provider_v8, provider_wasm) = self.provider_executor.foreign();
        let (consumer_v8, consumer_wasm) = self.consumer_executor.foreign();
        let native_provider = &self.native_provider;
        let native_output = &self.native_output;
        let original_provider_id = match self.provider {
            Language::Rust => native_provider.lock().identities[0].clone(),
            Language::JavaScript => provider_v8
                .as_ref()
                .unwrap()
                .portable_event_registrations()
                .await
                .unwrap()
                .into_iter()
                .next()
                .unwrap(),
            Language::Wasm => provider_wasm
                .as_ref()
                .unwrap()
                .observer()
                .event_registrations()
                .into_iter()
                .next()
                .unwrap(),
        };

        let value = match self.consumer {
            Language::Rust => native_output.lock().clone().unwrap(),
            Language::JavaScript => consumer_v8
                .as_ref()
                .unwrap()
                .snapshot()
                .last_trace()
                .unwrap()["portableEventWaterfall"]
                .as_str()
                .unwrap()
                .to_owned(),
            Language::Wasm => match ctx
                .try_service::<WasmOutputService>()
                .unwrap()
                .0
                .nodes
                .first()
            {
                Some(WasmValueNode::Text(value)) => value.clone(),
                other => panic!("bad Wasm waterfall output {other:?}"),
            },
        };
        let next_output = Arc::new(Mutex::new(None));
        let next_already_used = match self.consumer {
            Language::Rust => {
                let fiber = ctx
                    .spawn(PreparedPlugin::from_input(
                        NativeNextAlreadyUsedConsumer(next_output.clone()),
                        (),
                    ))
                    .await
                    .unwrap();
                let output = next_output.lock().clone().unwrap();
                fiber.dispose().await.unwrap();
                output.ends_with(match self.provider {
                    Language::JavaScript => ":second=nextAlreadyUsed",
                    Language::Rust | Language::Wasm => ":second=AlreadyUsed",
                })
            }
            Language::JavaScript => {
                let domain = V8CompatibilityDomainId::new(format!(
                    "around-matrix/next/{:?}/{:?}",
                    self.provider, self.consumer
                ))
                .unwrap();
                let executor = start_v8(domain.clone());
                let fiber = ctx
                    .spawn(v8(
                        executor.clone(),
                        "around-matrix-v8-next",
                        V8GuestConfig::portable_event_waterfall_next_already_used(domain),
                    ))
                    .await
                    .unwrap();
                let proven =
                    executor.snapshot().last_trace().unwrap()["portableEventNextAlreadyUsed"]
                        .as_str()
                        .unwrap()
                        .ends_with(match self.provider {
                            Language::JavaScript => ":second=nextAlreadyUsed",
                            Language::Rust | Language::Wasm => ":second=AlreadyUsed",
                        });
                fiber.dispose().await.unwrap();
                executor.release_owner_lease().await.unwrap();
                assert_v8_zero(&executor);
                proven
            }
            Language::Wasm => {
                let executor = Arc::new(WasmExecutor::new().unwrap());
                let fiber = ctx
                    .spawn(wasm(
                        executor.clone(),
                        "around-matrix-wasm-next",
                        "portable-event-waterfall-next-already-used",
                    ))
                    .await
                    .unwrap();
                fiber.dispose().await.unwrap();
                executor.observer().resources() == WasmResourceSnapshot::default()
            }
        };
        assert!(
            next_already_used,
            "typed second-use refusal missing for {:?}->{:?}",
            self.provider, self.consumer
        );
        let failure_output = Arc::new(Mutex::new(None));
        let mut failure_v8 = None;
        let mut failure_wasm = None;
        let failure_consumer = match self.consumer {
            Language::Rust => ctx
                .spawn(PreparedPlugin::from_input(
                    NativeWaterfallFailureConsumer(failure_output.clone()),
                    (),
                ))
                .await
                .unwrap(),
            Language::JavaScript => {
                let domain = V8CompatibilityDomainId::new(format!(
                    "around-matrix/failure/{:?}/{:?}",
                    self.provider, self.consumer
                ))
                .unwrap();
                let executor = start_v8(domain.clone());
                let fiber = ctx
                    .spawn(v8(
                        executor.clone(),
                        "around-matrix-v8-failure",
                        V8GuestConfig::portable_event_waterfall_listener_failure(domain),
                    ))
                    .await
                    .unwrap();
                let trace = executor.snapshot().last_trace().cloned().unwrap();
                let error = &trace["portableEventWaterfallError"];
                let receipt = executor
                    .resolved_event_failure_receipt(v8_receipt_id(error))
                    .await
                    .unwrap()
                    .unwrap_or_else(|| {
                        panic!("V8 Around failure receipt must resolve exactly once: {trace}")
                    });
                failure_output.lock().replace(AdapterFailure {
                    kind: error["kind"].as_str().unwrap().into(),
                    diagnostic: error["diagnostic"].as_str().unwrap().into(),
                    code: error["code"].as_str().unwrap().into(),
                    message: error["message"].as_str().unwrap().into(),
                    receipt,
                });
                failure_v8 = Some(executor);
                fiber
            }
            Language::Wasm => {
                let executor = Arc::new(WasmExecutor::new().unwrap());
                let fiber = ctx
                    .spawn(wasm(
                        executor.clone(),
                        "around-matrix-wasm-failure",
                        "portable-event-waterfall-listener-failure",
                    ))
                    .await
                    .unwrap();
                let structured = executor
                    .observer()
                    .waterfall_failure()
                    .expect("Wasm Around failure must retain its structured fields");
                failure_output.lock().replace(AdapterFailure {
                    kind: format!("{:?}", structured.kind),
                    diagnostic: structured.diagnostic,
                    code: structured.code.expect("Wasm Around failure code"),
                    message: structured.message.expect("Wasm Around failure message"),
                    receipt: structured
                        .registration_id
                        .expect("Wasm Around failure receipt"),
                });
                failure_wasm = Some(executor);
                fiber
            }
        };
        let failure = failure_output.lock().clone().unwrap();
        let (failure_kind, failure_code, failure_message) =
            around_failure(self.provider, self.consumer);
        assert_eq!(failure.kind, failure_kind);
        assert_eq!(failure.code, failure_code);
        assert_eq!(failure.message, failure_message);
        assert_eq!(
            failure.diagnostic,
            format!("{failure_code}: {failure_message}")
        );
        assert_eq!(failure.receipt, original_provider_id);
        failure_consumer.dispose().await.unwrap();
        if let Some(executor) = failure_v8 {
            executor.release_owner_lease().await.unwrap();
            assert_v8_zero(&executor);
        }
        if let Some(executor) = failure_wasm {
            assert_eq!(
                executor.observer().resources(),
                WasmResourceSnapshot::default()
            );
        }

        let wasm_trace_start = provider_wasm
            .as_ref()
            .map(|executor| executor.observer().trace().len());
        provider.restart().await.unwrap();
        let old_control_stale = match self.provider {
            Language::Rust => {
                let old = native_provider.lock().controls.remove(0);
                !old.remove()
            }
            Language::JavaScript => {
                provider_v8.as_ref().unwrap().snapshot().last_trace()
                    == Some(&json!({
                        "portableEventListener": "restart-probe",
                        "previousRegistration": "staleRegistration",
                    }))
            }
            // The guest returns an error from close unless removing its old
            Language::Wasm => provider_wasm.as_ref().unwrap().observer().trace()
                [wasm_trace_start.unwrap()..]
                .iter()
                .any(|entry| entry.starts_with("guest-close:g")),
        };
        assert!(old_control_stale);
        if let Some(executor) = &provider_v8 {
            assert_eq!(
                executor.snapshot().last_trace(),
                Some(&json!({
                    "portableEventListener": "restart-probe",
                    "previousRegistration": "staleRegistration",
                }))
            );
        }
        let replacement_provider_id = match self.provider {
            Language::Rust => native_provider.lock().identities[1].clone(),
            Language::JavaScript => provider_v8
                .as_ref()
                .unwrap()
                .portable_event_registrations()
                .await
                .unwrap()
                .into_iter()
                .next()
                .unwrap(),
            Language::Wasm => provider_wasm
                .as_ref()
                .unwrap()
                .observer()
                .event_registrations()
                .into_iter()
                .next()
                .unwrap(),
        };
        assert_ne!(original_provider_id, replacement_provider_id);
        consumer.restart().await.unwrap();
        let replacement_value = match self.consumer {
            Language::Rust => native_output.lock().clone().unwrap(),
            Language::JavaScript => consumer_v8
                .as_ref()
                .unwrap()
                .snapshot()
                .last_trace()
                .unwrap()["portableEventWaterfall"]
                .as_str()
                .unwrap()
                .to_owned(),
            Language::Wasm => match ctx
                .try_service::<WasmOutputService>()
                .unwrap()
                .0
                .nodes
                .first()
            {
                Some(WasmValueNode::Text(value)) => value.clone(),
                other => panic!("bad replacement Wasm waterfall output {other:?}"),
            },
        };
        assert_eq!(
            replacement_value,
            expected_around(self.provider, self.consumer)
        );
        let replacement_healthy =
            replacement_value == expected_around(self.provider, self.consumer);
        // A guest panic can poison the Wasm Store. Exercise it only after
        // the original generation has proved its retained control is stale.
        let mut structured_failures = Vec::new();
        for (input, suffix) in [("matrix-codec", "codec"), ("matrix-panic", "panic")] {
            let captured = Arc::new(Mutex::new(None));
            let observed = match self.consumer {
                Language::Rust => {
                    let fiber = ctx
                        .spawn(PreparedPlugin::from_input(
                            NativeStructuredFailureConsumer {
                                input,
                                output: captured.clone(),
                            },
                            (),
                        ))
                        .await
                        .unwrap();
                    let value = captured.lock().clone().unwrap();
                    fiber.dispose().await.unwrap();
                    value
                }
                Language::JavaScript => {
                    let domain = V8CompatibilityDomainId::new(format!(
                        "around-matrix/{suffix}/{:?}/{:?}",
                        self.provider, self.consumer
                    ))
                    .unwrap();
                    let executor = start_v8(domain.clone());
                    let config = if suffix == "codec" {
                        V8GuestConfig::portable_event_waterfall_listener_codec(domain)
                    } else {
                        V8GuestConfig::portable_event_waterfall_listener_panic(domain)
                    };
                    let fiber = ctx
                        .spawn(v8(executor.clone(), "around-matrix-v8-structured", config))
                        .await
                        .unwrap();
                    let trace = executor.snapshot().last_trace().cloned().unwrap();
                    let error = &trace["portableEventWaterfallError"];
                    let receipt = executor
                        .resolved_event_failure_receipt(v8_receipt_id(error))
                        .await
                        .unwrap()
                        .expect("V8 structured receipt");
                    let value = StructuredAroundFailure {
                        kind: error["kind"].as_str().unwrap().into(),
                        diagnostic: error["diagnostic"].as_str().unwrap().into(),
                        code: error["code"].as_str().map(Into::into),
                        message: error["message"].as_str().map(Into::into),
                        receipt,
                    };
                    fiber.dispose().await.unwrap();
                    executor.release_owner_lease().await.unwrap();
                    assert_v8_zero(&executor);
                    value
                }
                Language::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    let command = if suffix == "codec" {
                        "portable-event-waterfall-listener-codec"
                    } else {
                        "portable-event-waterfall-listener-panic"
                    };
                    let fiber = ctx
                        .spawn(wasm(
                            executor.clone(),
                            "around-matrix-wasm-structured",
                            command,
                        ))
                        .await
                        .unwrap();
                    let value = executor.observer().waterfall_failure().unwrap();
                    let observed = StructuredAroundFailure {
                        kind: format!("{:?}", value.kind),
                        diagnostic: value.diagnostic,
                        code: value.code,
                        message: value.message,
                        receipt: value.registration_id.expect("Wasm structured receipt"),
                    };
                    fiber.dispose().await.unwrap();
                    assert_eq!(
                        executor.observer().resources(),
                        WasmResourceSnapshot::default()
                    );
                    observed
                }
            };
            assert_eq!(observed.receipt, replacement_provider_id);
            structured_failures.push(observed);
        }
        let codec_failure = structured_failures.remove(0);
        let panic_failure = structured_failures.remove(0);

        self.output.lock().replace(AroundCellReceipt {
            success: value,
            next_already_used,
            failure,
            provider_id: original_provider_id,
            replacement_provider_id: replacement_provider_id.clone(),
            old_control_stale,
            replacement_healthy,
            codec_failure,
            panic_failure,
        });
        consumer.dispose().await.unwrap();
        if let Some(executor) = &provider_wasm {
            // The intentional trap can leave this Store unable to enter guest
            // close. Verify recovery before disposing the matrix member.
            provider.restart().await.unwrap();
            let registrations = executor.observer().event_registrations();
            assert_eq!(registrations.len(), 1);
            assert_ne!(registrations[0], replacement_provider_id);
        }
        provider.dispose().await.unwrap();
        if self.provider == Language::Rust {
            let replacement = native_provider.lock().controls.remove(0);
            assert!(!replacement.remove());
        }
        for executor in consumer_v8.into_iter().chain(provider_v8) {
            executor.release_owner_lease().await.unwrap();
            assert_v8_zero(&executor);
        }
        for executor in provider_wasm.iter().chain(consumer_wasm.iter()) {
            assert_eq!(
                executor.observer().resources(),
                WasmResourceSnapshot::default()
            );
        }
        Ok(())
    }
}

fn expected_around(provider: Language, consumer: Language) -> String {
    let input = match consumer {
        Language::Rust => "rust",
        Language::JavaScript => "v8",
        Language::Wasm => "wasm",
    };
    let tail = |value: String| match consumer {
        Language::Rust => format!("rust-tail:{value}"),
        Language::JavaScript => format!("v8-tail:{value}"),
        Language::Wasm => format!("wasm-tail:{value}"),
    };
    match provider {
        Language::Rust => format!("{}:native-after", tail(format!("native-before:{input}"))),
        Language::JavaScript => format!("{}:return", tail(format!("{input}:v8"))),
        Language::Wasm => format!("{}:wasm-after", tail(format!("{input}:wasm-before"))),
    }
}

fn around_failure(
    provider: Language,
    consumer: Language,
) -> (&'static str, &'static str, &'static str) {
    let kind = match consumer {
        Language::Rust => "ReturnedError",
        Language::JavaScript => "listenerDomain",
        Language::Wasm => "ReturnedError",
    };
    match provider {
        Language::Rust => (
            kind,
            "matrix/around-native",
            "native Around provider refused after Next",
        ),
        Language::JavaScript => (
            kind,
            "matrix/around-v8",
            "V8 Around provider refused after Next",
        ),
        Language::Wasm => (
            kind,
            "matrix/around-wasm",
            "Wasm Around provider refused after Next",
        ),
    }
}

const JS_IDENTITY_FIXTURE: &[u8] = include_bytes!("../../../../cordis-js-exact-prototype/fixtures/scenarios/service-object-identity.mjs");

const JS_REENTRY_FIXTURE: &[u8] =
    include_bytes!("../../../../cordis-js-exact-prototype/fixtures/scenarios/service-reentry.mjs");

fn add_js_pair(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
    executor: &Arc<V8ActorExecutor>,
    fixture: (&str, &[u8]),
    configs: [V8GuestConfig; 2],
    mut parent: Option<cordis_loader::EntryId>,
) -> [cordis_loader::EntryId; 2] {
    let (filename, source) = fixture;
    let [provider, consumer] = configs;
    [("provider", provider), ("consumer", consumer)].map(|(role, config)| {
        let key = format!("around-matrix/{filename}/{role}");
        let executor = executor.clone();
        let plugin_id = key.clone();
        let mut entry = PluginEntry::new(json!({"key": key}));
        let expected = entry.config.clone();
        entry.key = Some(key.clone());
        catalog
            .add_ready(
                PreparedTargetIdentity::new(
            &key,
            "cordis-js-identity-fixture",
            Some("1.0.0"),
            Sha256Digest::of(source),
            filename,
            Sha256Digest::of(source),
            "v8",
            "cordis-exact-js",
            "executor-local",
            "trusted-host",
        )
                .unwrap(),
                move |request: PluginRequest<'_>| {
                    validate(request, &expected)?;
                    let plugin = ForeignPlugin::new(plugin_id.as_str(), executor.clone())
                        .with_inject(config.inject());
                    let input = plugin.prepare(config.clone()).unwrap();
                    Ok(PreparedPlugin::from_input(plugin, input))
                },
            )
            .unwrap();
        let id = plan.add_plugin(parent.as_ref(), entry).unwrap();
        parent = Some(id.clone());
        id
    })
}

#[cfg(test)]
cordis_test! {
    timeout_ms = 60_000,
    async fn one_loader_graph_exercises_all_nine_real_around_adapter_cells() {
    let root = Context::new();
    let mut catalog = PreparedTargetCatalogBuilder::new();
    let mut plan = LoadPlanBuilder::new();
    let matrix = register_around_matrix(&mut catalog, &mut plan);
    let catalog = catalog.finish();
    let outcome = plan.finish().unwrap().load(&root, &catalog).await;
    verify_around_matrix(matrix, &root, &outcome).await;
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    verify_event_store_drained(&root).await;
}
}

type AroundRow = (
    cordis_loader::EntryId,
    Language,
    Language,
    Arc<Mutex<Option<AroundCellReceipt>>>,
);

pub(crate) struct AroundMatrix {
    js: Arc<V8ActorExecutor>,
    js_provider: cordis_loader::EntryId,
    js_consumer: cordis_loader::EntryId,
    rows: Vec<AroundRow>,
}

pub(crate) fn register_around_matrix(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
) -> AroundMatrix {
    let wasm = Arc::new(WasmExecutor::new().unwrap());
    let mut rows = Vec::new();
    let domain = V8CompatibilityDomainId::new("fixture/t106-combined-identity").unwrap();
    let js = start_v8(domain.clone());
    let [js_provider, js_consumer] = add_js_pair(
        catalog,
        plan,
        &js,
        ("service-object-identity.mjs", JS_IDENTITY_FIXTURE),
        [
            V8GuestConfig::service_identity_provider(domain.clone()),
            V8GuestConfig::service_identity_consumer(domain.clone(), false),
        ],
        None,
    );
    let mut parent = Some(js_consumer.clone());
    let mut n = 0;
    for provider in Language::ALL {
        for consumer in Language::ALL {
            n += 1;
            let key = format!("around-matrix/{n}");
            let cfg = config(n, provider, consumer, &key);
            let output = Arc::new(Mutex::new(None));
            let native_provider = Arc::new(Mutex::new(NativeAroundState::default()));
            let native_state = native_provider.clone();
            let native_output = Arc::new(Mutex::new(None));
            let native_result = native_output.clone();
            let provider_executor = EventExecutor::new(provider, &format!("{key}/provider"), &wasm);
            let consumer_executor = EventExecutor::new(consumer, &format!("{key}/consumer"), &wasm);
            let (provider_id, provider_fiber) = provider_executor.add(
                (catalog, plan),
                parent.as_ref().unwrap(),
                &format!("{key}/provider"),
                move |fiber| capture(NativeAround(native_state.clone()), (), fiber),
                V8GuestConfig::portable_event_restart_probe_listener,
                "portable-event-around-retained",
            );
            let (consumer_id, consumer_fiber) = consumer_executor.add(
                (catalog, plan),
                &provider_id,
                &format!("{key}/consumer"),
                move |fiber| capture(NativeWaterfallConsumer(native_result.clone()), (), fiber),
                V8GuestConfig::portable_event_waterfall_consumer,
                "portable-event-waterfall",
            );
            let probe = AroundCell {
                provider,
                consumer,
                output: output.clone(),
                provider_fiber,
                consumer_fiber,
                provider_executor,
                consumer_executor,
                native_provider,
                native_output,
            };
            let id = add_event_entry(
                catalog,
                plan,
                Some(&consumer_id),
                identity(&key),
                cfg,
                move || PreparedPlugin::from_input(probe.clone(), ()),
            );
            parent = Some(id.clone());
            rows.push((id, provider, consumer, output));
        }
    }
    AroundMatrix {
        js,
        js_provider,
        js_consumer,
        rows,
    }
}
