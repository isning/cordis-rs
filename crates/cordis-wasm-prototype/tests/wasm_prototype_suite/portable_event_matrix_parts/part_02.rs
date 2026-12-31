impl Plugin for Cell {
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
        let (pv8, pwasm) = self.provider_executor.foreign();
        let (cv8, cwasm) = self.consumer_executor.foreign();
        let native_provider_identity = &self.native_provider_identity;
        let native = &self.native;
        let provider_id = match self.provider {
            Language::Rust => native_provider_identity.lock().clone().unwrap(),
            Language::JavaScript => pv8
                .as_ref()
                .unwrap()
                .portable_event_registrations()
                .await
                .unwrap()
                .into_iter()
                .next()
                .expect("V8 provider registration"),
            Language::Wasm => pwasm
                .as_ref()
                .unwrap()
                .observer()
                .event_registrations()
                .into_iter()
                .next()
                .expect("Wasm provider registration"),
        };
        let success = match self.consumer {
            Language::Rust => native.lock().clone().unwrap(),
            Language::JavaScript => {
                cv8.as_ref().unwrap().snapshot().last_trace().unwrap()["portableEvent"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            }
            Language::Wasm => {
                let output = ctx.try_service::<WasmOutputService>().unwrap();
                match output.0.nodes.first() {
                    Some(WasmValueNode::Text(v)) => v.clone(),
                    x => panic!("bad Wasm output {x:?}"),
                }
            }
        };
        consumer.dispose().await.unwrap();
        let (input, code, message) = domain(self.provider);
        let failure = match self.consumer {
            Language::Rust => {
                let result = Arc::new(Mutex::new(None));
                let fiber = ctx
                    .spawn(PreparedPlugin::from_input(
                        NativeFailureConsumer {
                            input,
                            output: result.clone(),
                        },
                        (),
                    ))
                    .await
                    .unwrap();
                let value = result.lock().clone().unwrap();
                fiber.dispose().await.unwrap();
                value
            }
            Language::JavaScript => {
                let domain = V8CompatibilityDomainId::new(format!(
                    "event-matrix/failure/{:?}/{:?}",
                    self.provider, self.consumer
                ))
                .unwrap();
                let executor = start_v8(domain.clone());
                let fiber = ctx
                    .spawn(v8(
                        executor.clone(),
                        "event-matrix-v8-failure",
                        V8GuestConfig::portable_event_domain_failure(domain),
                    ))
                    .await
                    .unwrap();
                let trace = executor.snapshot().last_trace().cloned().unwrap();
                let error = &trace["portableEventError"];
                assert_eq!(error["kind"], "listenerDomain");
                let value = AdapterFailure {
                    kind: error["kind"].as_str().unwrap().into(),
                    diagnostic: error["diagnostic"].as_str().unwrap().into(),
                    code: error["code"].as_str().unwrap().into(),
                    message: error["message"].as_str().unwrap().into(),
                    receipt: executor
                        .resolved_event_failure_receipt(v8_receipt_id(error))
                        .await
                        .unwrap()
                        .expect("V8 occurrence receipt must resolve exactly once"),
                };
                fiber.dispose().await.unwrap();
                executor.release_owner_lease().await.unwrap();
                assert_v8_zero(&executor);
                value
            }
            Language::Wasm => {
                let executor = Arc::new(WasmExecutor::new().unwrap());
                let fiber = ctx
                    .spawn(wasm(
                        executor.clone(),
                        "event-matrix-wasm-failure",
                        "portable-event-query-domain",
                    ))
                    .await
                    .unwrap();
                let output = ctx.try_service::<WasmOutputService>().unwrap();
                let nodes = &output.0.nodes;
                let fields = match nodes.first() {
                    Some(WasmValueNode::Fields(fields)) => fields,
                    x => panic!("bad structured Wasm failure output {x:?}"),
                };
                let field = |name: &str| {
                    let (_, index) = fields
                        .iter()
                        .find(|(field, _)| field == name)
                        .unwrap_or_else(|| panic!("missing Wasm failure field {name}"));
                    nodes
                        .get(*index as usize)
                        .unwrap_or_else(|| panic!("invalid Wasm failure field {name}"))
                };
                let kind = match field("kind") {
                    WasmValueNode::Text(value) => value.clone(),
                    value => panic!("bad Wasm failure kind {value:?}"),
                };
                let diagnostic = match field("diagnostic") {
                    WasmValueNode::Text(value) => value.clone(),
                    value => panic!("bad Wasm failure diagnostic {value:?}"),
                };
                let code = match field("code") {
                    WasmValueNode::Text(value) => value.clone(),
                    value => panic!("bad Wasm failure code {value:?}"),
                };
                let message = match field("message") {
                    WasmValueNode::Text(value) => value.clone(),
                    value => panic!("bad Wasm failure message {value:?}"),
                };
                let receipt = match field("receipt") {
                    WasmValueNode::Unsigned(value) => u32::try_from(*value).unwrap(),
                    value => panic!("bad Wasm failure receipt {value:?}"),
                };
                assert_eq!(diagnostic, format!("{code}: {message}"));
                let value = AdapterFailure {
                    kind,
                    diagnostic,
                    code,
                    message,
                    receipt: executor
                        .observer()
                        .invocation_receipt(receipt)
                        .expect("Wasm WIT receipt must resolve to its Core occurrence"),
                };
                fiber.dispose().await.unwrap();
                assert_eq!(
                    executor.observer().resources(),
                    WasmResourceSnapshot::default()
                );
                value
            }
        };
        let expected_kind = match self.consumer {
            Language::Rust => "ReturnedError",
            Language::JavaScript => "listenerDomain",
            Language::Wasm => "returned-error",
        };
        assert_eq!(failure.kind, expected_kind);
        assert_eq!(failure.code, code);
        assert_eq!(failure.message, message);
        assert_eq!(failure.diagnostic, format!("{code}: {message}"));
        assert_eq!(failure.receipt, provider_id);
        provider.dispose().await.unwrap();
        let tail = self.tail.lock().clone().unwrap();
        let miss = self.miss.lock().clone().unwrap();
        tail.dispose().await.unwrap();
        miss.dispose().await.unwrap();
        if let Some(e) = cv8 {
            e.release_owner_lease().await.unwrap();
            assert_v8_zero(&e);
        }
        if let Some(e) = pv8 {
            e.release_owner_lease().await.unwrap();
            assert_v8_zero(&e);
        }
        let wasm_zero = pwasm
            .iter()
            .chain(cwasm.iter())
            .all(|e| e.observer().resources() == WasmResourceSnapshot::default());
        self.receipt.lock().replace(CellReceipt {
            provider: self.provider,
            consumer: self.consumer,
            success,
            provider_id,
            failure_id: failure.receipt,
            failure_kind: failure.kind,
            failure_code: failure.code,
            miss_calls: self.miss_calls.load(Ordering::SeqCst),
            tail_calls: self.tail_calls.load(Ordering::SeqCst),
            provider_disposed: provider.state() == FiberState::Disposed,
            consumer_disposed: consumer.state() == FiberState::Disposed,
            zero: wasm_zero,
        });
        Ok(())
    }
}

pub(crate) fn assert_v8_zero(executor: &V8ActorExecutor) {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_event_callbacks(), 0);
    assert_eq!(snapshot.live_foreign_contexts(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_explicit_runtimes(), 0);
    assert_eq!(snapshot.live_generation_handles(), 0);
    assert_eq!(snapshot.live_function_effects(), 0);
    assert_eq!(snapshot.live_component_effects(), 0);
    assert_eq!(snapshot.live_service_values(), 0);
    assert_eq!(snapshot.live_portable_providers(), 0);
    assert_eq!(snapshot.live_portable_invocations(), 0);
    assert_eq!(snapshot.live_capability_owned(), 0);
    assert_eq!(snapshot.live_capability_refs(), 0);
    assert_eq!(snapshot.live_capability_senders(), 0);
    assert_eq!(snapshot.live_capability_receivers(), 0);
    assert_eq!(snapshot.live_portable_event_waterfalls(), 0);
    assert_eq!(snapshot.live_mixin_registrations(), 0);
    assert_eq!(snapshot.live_child_fibers(), 0);
    assert_eq!(snapshot.retained_child_records(), 0);
    assert_eq!(snapshot.retained_registry_identities(), 0);
    assert_eq!(snapshot.js_registry_runtime_projections(), 0);
    assert_eq!(snapshot.js_child_fiber_projections(), 0);
    assert_eq!(snapshot.live_effect_callbacks(), 0);
    assert_eq!(snapshot.live_effect_children(), 0);
    assert_eq!(snapshot.live_effect_tokens(), 0);
    assert_eq!(snapshot.live_dispatch_sessions(), 0);
    assert_eq!(snapshot.live_event_registrations(), 0);
    assert_eq!(snapshot.live_next_tokens(), 0);
    assert_eq!(snapshot.live_prepared_configs(), 0);
    assert!(!snapshot.owner_lease_live());
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}

pub(crate) fn identity(key: &str) -> PreparedTargetIdentity {
    let art = include_bytes!("../../../../cordis-executor/fixtures/portable/generated_lookup.rs");
    let executor_id = format!("rust-v8-wasmtime@{WASMTIME_VERSION}");
    PreparedTargetIdentity::new(
            key,
            "cordis-event-matrix",
            Some("1.0.0"),
            Sha256Digest::of(art),
            "generated_lookup.rs",
            component_import_graph::digest(),
            &executor_id,
            "cordis-portable-event@1",
            "generated-portable",
            "trusted-host",
        )
    .unwrap()
}
fn config(cell: usize, p: Language, c: Language, key: &str) -> Value {
    json!({"schema":"cordis.portable.event.matrix.v1","cell":cell,"provider":p.label(),"consumer":c.label(),"key":key})
}
fn validate(r: PluginRequest<'_>, expected: &Value) -> Result<(), TargetFailure> {
    if r.resolve_key() != expected["key"].as_str().unwrap() || r.config() != expected {
        return Err(TargetFailure::new(
            TargetPhase::OccurrenceConfig,
            "event matrix occurrence mismatch",
        )
        .unwrap());
    }
    Ok(())
}
fn spawned(outcome: &LoadOutcome, id: &cordis_loader::EntryId) -> FiberHandle {
    match outcome.entry(id).unwrap() {
        EntryOutcome::Spawned { fiber_handle, .. } => fiber_handle.clone(),
        x => panic!("not spawned {x:?}"),
    }
}

#[cfg(test)]
cordis_test! {
    timeout_ms = 60_000,
    async fn one_loader_graph_exercises_all_nine_real_event_query_adapter_cells() {
    let root = Context::new();
    let mut catalog = PreparedTargetCatalogBuilder::new();
    let mut plan = LoadPlanBuilder::new();
    let matrix = register_query_matrix(&mut catalog, &mut plan);
    let catalog = catalog.finish();
    assert_eq!(catalog.bindings().len(), 47);
    let outcome = plan.finish().unwrap().load(&root, &catalog).await;
    verify_query_matrix(matrix, &root, &outcome).await;
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    verify_event_store_drained(&root).await;
}
}

type QueryRow = (cordis_loader::EntryId, Arc<Mutex<Option<CellReceipt>>>);

pub(crate) struct QueryMatrix {
    js: Arc<V8ActorExecutor>,
    reentry_provider: cordis_loader::EntryId,
    reentry_consumer: cordis_loader::EntryId,
    rows: Vec<QueryRow>,
}

impl QueryMatrix {
    pub(crate) fn facade_provider(&self, outcome: &LoadOutcome) -> FiberHandle {
        spawned(outcome, &self.reentry_provider)
    }
}

pub(crate) fn register_query_matrix(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
) -> QueryMatrix {
    let wasm = Arc::new(WasmExecutor::new().unwrap());
    let mut rows = Vec::new();
    let reentry_domain = V8CompatibilityDomainId::new("fixture/t106-combined-reentry").unwrap();
    let js = start_v8(reentry_domain.clone());
    let [reentry_provider, reentry_consumer] = add_js_pair(
        catalog,
        plan,
        &js,
        ("service-reentry.mjs", JS_REENTRY_FIXTURE),
        [
            V8GuestConfig::service_reentry_provider(reentry_domain.clone(), true),
            V8GuestConfig::service_reentry_consumer(reentry_domain),
        ],
        None,
    );
    let mut parent = Some(reentry_consumer.clone());
    let mut n = 0;
    for p in Language::ALL {
        for c in Language::ALL {
            n += 1;
            let key = format!("event-matrix/{n}");
            let cfg = config(n, p, c, &key);
            let receipt = Arc::new(Mutex::new(None));
            let miss_calls = Arc::new(AtomicUsize::new(0));
            let tail_calls = Arc::new(AtomicUsize::new(0));
            let (miss_id, miss) = add_query_probe(
                catalog,
                plan,
                parent.as_ref().unwrap(),
                &format!("{key}/miss"),
                MissProbe(miss_calls.clone()),
            );
            let native_provider_identity = Arc::new(Mutex::new(None));
            let provider_identity = native_provider_identity.clone();
            let native = Arc::new(Mutex::new(None));
            let native_output = native.clone();
            let provider_executor = EventExecutor::new(p, &format!("{key}/provider"), &wasm);
            let consumer_executor = EventExecutor::new(c, &format!("{key}/consumer"), &wasm);
            let (provider_id, provider_fiber) = provider_executor.add(
                (catalog, plan),
                &miss_id,
                &format!("{key}/provider"),
                move |fiber| capture(NativeProvider(provider_identity.clone()), (), fiber),
                V8GuestConfig::portable_event_query_listener,
                "portable-event-provide",
            );
            let (tail_id, tail) = add_query_probe(
                catalog,
                plan,
                &provider_id,
                &format!("{key}/tail"),
                TailProbe(tail_calls.clone()),
            );
            let (consumer_id, consumer_fiber) = consumer_executor.add(
                (catalog, plan),
                &tail_id,
                &format!("{key}/consumer"),
                move |fiber| capture(NativeConsumer(native_output.clone()), (), fiber),
                V8GuestConfig::portable_event_query_consumer,
                "portable-event-query",
            );
            let probe = Cell {
                provider: p,
                consumer: c,
                receipt: receipt.clone(),
                miss,
                tail,
                miss_calls,
                tail_calls,
                provider_fiber,
                consumer_fiber,
                provider_executor,
                consumer_executor,
                native_provider_identity,
                native,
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
            rows.push((id, receipt));
        }
    }
    QueryMatrix {
        js,
        reentry_provider,
        reentry_consumer,
        rows,
    }
}

pub(crate) async fn verify_query_matrix(
    matrix: QueryMatrix,
    root: &Context,
    outcome: &LoadOutcome,
) {
    let reentry_provider = matrix.facade_provider(outcome);
    let QueryMatrix {
        js,
        reentry_consumer,
        rows,
        ..
    } = matrix;
    let reentry_consumer = spawned(outcome, &reentry_consumer);
    assert_eq!(reentry_provider.state(), FiberState::Active);
    assert_eq!(reentry_consumer.state(), FiberState::Active);
    assert_eq!(js.snapshot().live_service_values(), 1);
    assert_eq!(js.snapshot().live_portable_providers(), 1);
    let reentry_official: Value = serde_json::from_str(include_str!("../../../../cordis-js-exact-prototype/artifacts/official-service-reentry.json"))
    .unwrap();
    assert_eq!(
        reentry_official["cordis"]["commit"],
        "911b19dc13d7c48475ac015682be4d6677d31491"
    );
    let reentry_checkpoints = reentry_official["checkpoints"].as_array().unwrap();
    assert_eq!(js.snapshot().completed_traces(), &reentry_checkpoints[..2]);
    reentry_facade::assert_echo(root).await;
    let mut exact_occurrences = Vec::new();
    for (id, receipt) in &rows {
        assert_eq!(spawned(outcome, id).state(), FiberState::Active);
        let r = receipt.lock();
        let r = r.as_ref().unwrap();
        assert_eq!(r.success, expected(r.provider, r.consumer));
        assert_eq!(r.failure_id, r.provider_id);
        assert!(!exact_occurrences.contains(&r.provider_id));
        exact_occurrences.push(r.provider_id.clone());
        assert_eq!(
            r.failure_kind,
            match r.consumer {
                Language::Rust => "ReturnedError",
                Language::JavaScript => "listenerDomain",
                Language::Wasm => "returned-error",
            }
        );
        assert_eq!(r.failure_code, domain(r.provider).1);
        assert_eq!(r.miss_calls, 2);
        assert_eq!(r.tail_calls, 0);
        assert!(r.provider_disposed && r.consumer_disposed && r.zero);
    }
    for (id, _) in rows.iter().rev() {
        spawned(outcome, id).dispose().await.unwrap();
    }
    reentry_consumer.dispose().await.unwrap();
    reentry_provider.dispose().await.unwrap();
    assert_eq!(js.snapshot().completed_traces(), &reentry_checkpoints[..4]);
    js.release_owner_lease().await.unwrap();
    assert_v8_zero(&js);
    assert_eq!(js.snapshot().live_service_values(), 0);
    assert_eq!(js.snapshot().live_portable_providers(), 0);
    assert_eq!(js.snapshot().live_domain_leases(), 0);
}

struct AroundCellReceipt {
    success: String,
    next_already_used: bool,
    failure: AdapterFailure,
    provider_id: ListenerRegistrationId,
    replacement_provider_id: ListenerRegistrationId,
    old_control_stale: bool,
    replacement_healthy: bool,
    codec_failure: StructuredAroundFailure,
    panic_failure: StructuredAroundFailure,
}

#[derive(Clone)]
struct AroundCell {
    provider: Language,
    consumer: Language,
    output: Arc<Mutex<Option<AroundCellReceipt>>>,
    provider_fiber: FiberCapture,
    consumer_fiber: FiberCapture,
    provider_executor: EventExecutor,
    consumer_executor: EventExecutor,
    native_provider: Arc<Mutex<NativeAroundState>>,
    native_output: Arc<Mutex<Option<String>>>,
}
