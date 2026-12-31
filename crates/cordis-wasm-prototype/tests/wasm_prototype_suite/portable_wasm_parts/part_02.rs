impl Plugin for NativeMatrixProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let retained = Arc::clone(&self.0);
        let _carrier = context.provide_native_call::<EchoCarrier, _, _>(
            move |call: NativePortableAdmittedCall<EchoCarrier>| {
                let retained = Arc::clone(&retained);
                async move {
                    let mut owned = call.owned.into_iter();
                    let mut borrowed = call.borrowed.into_iter();
                    let owner = owned.next().expect("generated owner");
                    let reference = borrowed.next().expect("generated borrow");
                    assert!(owned.next().is_none() && borrowed.next().is_none());
                    retained.claims.lock().replace((owner, reference));
                    let request = GeneratedEcho::decode_request(call.request)
                        .expect("generated request decodes");
                    Ok(GeneratedEcho::encode_response(GeneratedEchoResponse {
                        text: format!("retained:{}", request.text),
                        bytes: request.suffix,
                    })
                    .expect("generated response encodes"))
                }
            },
        )?;
        let retained = Arc::clone(&self.0);
        let capability = capture_foreign_context(&context).unwrap();
        let _trigger = context.provide_native::<CapabilityTrigger, _, _>(move |request| {
            let retained = Arc::clone(&retained);
            let capability = capability.clone();
            async move {
                let (owner, reference) = retained
                    .claims
                    .lock()
                    .take()
                    .expect("matrix provider retained claims");
                let response = reference
                    .invoke(matrix_callback_packet(&request.text))
                    .await
                    .map_err(|error| PortableServiceFailure {
                        code: "matrix/native-capability".into(),
                        message: format!("{error:?}"),
                        receipt: None, status: None,
                    })?;
                if request.text == "trigger-double" {
                    reference
                        .invoke(matrix_callback_packet("trigger-double-extra"))
                        .await
                        .map_err(|error| PortableServiceFailure {
                            code: "matrix/native-capability-extra".into(),
                            message: format!("{error:?}"),
                            receipt: None, status: None,
                        })?;
                }
                let expected = matrix_callback_packet(&request.text);
                assert_eq!(&response.nodes[..expected.nodes.len()], expected.nodes);
                let payload_validations = 1;
                let callback_entry_receipt = matrix_callback_receipt(&response);
                let futures_settled = 1;
                let PortableValueNode::Text(response) = &response.nodes[2] else {
                    panic!("matrix callback response retains its generated record text")
                };
                let (sender, mut receiver) =
                    reference
                        .open_stream(0)
                        .map_err(|error| PortableServiceFailure {
                            code: "matrix/native-stream".into(),
                            message: format!("{error:?}"),
                            receipt: None, status: None,
                        })?;
                let mut streamed = Vec::new();
                let mut zero_credit_checkpoints = 0;
                for item in ["stream:native-provider", "stream:native-provider:second"] {
                    let mut sending = Box::pin(sender.send(text_packet(item)));
                    tokio::select! {
                        checkpoint = capability.wait_for_portable_stream_waiters(1, 0) => {
                            checkpoint.map_err(|error| PortableServiceFailure {
                                code: "matrix/native-checkpoint".into(),
                                message: error.to_string(),
                                receipt: None, status: None,
                            })?;
                            zero_credit_checkpoints += 1;
                        }
                        result = &mut sending => {
                            panic!("native sender completed before the zero-credit checkpoint: {result:?}");
                        }
                    }
                    receiver.grant(1).map_err(|error| PortableServiceFailure {
                        code: "matrix/native-credit".into(),
                        message: format!("{error:?}"),
                        receipt: None, status: None,
                    })?;
                    sending.await.map_err(|error| PortableServiceFailure {
                        code: "matrix/native-send".into(),
                        message: format!("{error:?}"),
                        receipt: None, status: None,
                    })?;
                    let packet = receiver
                        .recv()
                        .await
                        .map_err(|error| PortableServiceFailure {
                            code: "matrix/native-recv".into(),
                            message: format!("{error:?}"),
                            receipt: None, status: None,
                        })?
                        .expect("ordered streamed item");
                    let Some(PortableValueNode::Text(item)) = packet.nodes.first() else {
                        panic!("matrix stream response is text")
                    };
                    streamed.push(item.clone());
                }
                assert_eq!(streamed, ["stream:native-provider", "stream:native-provider:second"]);
                receiver
                    .close()
                    .await
                    .map_err(|error| PortableServiceFailure {
                        code: "matrix/native-close".into(),
                        message: format!("{error:?}"),
                        receipt: None, status: None,
                    })?;
                owner
                    .release()
                    .await
                    .map_err(|error| PortableServiceFailure {
                        code: "matrix/native-release".into(),
                        message: format!("{error:?}"),
                        receipt: None, status: None,
                    })?;
                retained.observation.lock().replace(MatrixProtocolObservation {
                    owner_transfers: 1,
                    borrowed_calls: 1,
                    payload_validations,
                    callback_entry_receipt,
                    futures_settled,
                    zero_credit_checkpoints,
                    ordered_items: streamed.len() as u8,
                });
                Ok(GeneratedEchoResponse {
                    text: format!("{response}:{}:true", streamed[0]),
                    bytes: request.suffix,
                })
            }
        })?;
        Ok(())
    }
}

fn native_matrix_provider(retained: Arc<NativeMatrixRetained>) -> PreparedPlugin {
    let plugin = NativeMatrixProvider(retained);
    PreparedPlugin::from_input(plugin, ())
}

async fn invoke_native_matrix_source(
    context: &ForeignContext,
    transfer_stream: bool,
    source_identity: &str,
    callback_ledger: Arc<Mutex<Vec<MatrixCallbackEntry>>>,
) {
    let issue = |role: &'static str| {
        let source_identity = source_identity.to_owned();
        let ledger = Arc::clone(&callback_ledger);
        move |mut packet: ValuePacket| {
            let source_identity = source_identity.clone();
            let ledger = Arc::clone(&ledger);
            async move {
                let invocation_identity = matrix_callback_invocation(&packet);
                let mut ledger = ledger.lock();
                let entry = MatrixCallbackEntry {
                    source_identity,
                    endpoint_role: role.into(),
                    invocation_identity,
                    ordinal: ledger.len() as u64 + 1,
                };
                ledger.push(entry.clone());
                packet
                    .nodes
                    .push(PortableValueNode::Text(matrix_callback_entry_receipt(
                        &entry,
                    )));
                Ok(packet)
            }
        }
    };
    let owner = context
        .issue_native_capability::<GeneratedCapabilityOwner, _, _>(issue("owner"))
        .unwrap();
    let borrow_owner = context
        .issue_native_capability::<GeneratedCapabilityBorrow, _, _>(issue("borrow"))
        .unwrap();
    let mut envelope = PortableCallEnvelope::new(
        GeneratedEcho::encode_request(GeneratedEchoRequest {
            text: "rust-source".into(),
            suffix: vec![1, 2, 3],
        })
        .unwrap(),
    )
    .attach_transfer(owner.stage_call_transfer())
    .map_err(|_| ())
    .unwrap()
    .attach_borrow(borrow_owner.stage_call_borrow())
    .map_err(|_| ())
    .unwrap();
    let result = if transfer_stream {
        let reference = borrow_owner.borrow(context).unwrap();
        let (sender, receiver) = reference.open_stream(0).unwrap();
        let (receiver, sender) = generated_assign_stream_control_halves(sender, receiver);
        let retained: Arc<Mutex<Option<NativePortableStreamReceiver<GeneratedCapabilityBorrow>>>> =
            Arc::new(Mutex::new(Some(receiver)));
        let control = retained.clone();
        let _control = context
            .provide_native::<GeneratedStreamControl, _, _>(move |request| {
                let control = control.clone();
                async move {
                    let mut receiver = control.lock().take().unwrap();
                    receiver.grant(1).unwrap();
                    let item = receiver.recv().await.unwrap().unwrap();
                    control.lock().replace(receiver);
                    let PortableValueNode::Text(text) = item.nodes.first().unwrap() else {
                        panic!("generated stream-control receives text")
                    };
                    Ok(GeneratedEchoResponse {
                        text: text.clone(),
                        bytes: request.suffix,
                    })
                }
            })
            .unwrap();
        envelope = envelope.attach_stream_sender(sender.stage_call_transfer());
        context
            .try_native::<MatrixEchoCarrier>()
            .unwrap()
            .invoke_call(envelope)
            .await
    } else {
        context
            .try_native::<EchoCarrier>()
            .unwrap()
            .invoke_call(envelope)
            .await
    };
    result.map_err(|failure| failure.into_parts().0).unwrap();
}

fn matrix_v8(
    executor: &Arc<V8ActorExecutor>,
    id: &'static str,
    config: V8GuestConfig,
) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(id, Arc::clone(executor));
    let input = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

struct MatrixWasmStreamResult {
    items: Vec<String>,
    destination: MatrixProtocolObservation,
}

async fn exercise_generated_wasm_stream(
    source_context: &Context,
    marker: &str,
) -> MatrixWasmStreamResult {
    let snapshot = capture_foreign_context(source_context).unwrap();
    let mut observed = Vec::new();
    let mut destination_bytes = None;
    let mut zero_credit_checkpoints = 0;
    for index in 0..2 {
        let context = source_context.clone();
        let text = format!("{marker}:{index}");
        let mut sending = tokio::spawn(async move {
            context
                .try_native::<GeneratedEcho>()
                .unwrap()
                .invoke(GeneratedEchoRequest {
                    text,
                    suffix: vec![7, 8, 9],
                })
                .await
        });
        tokio::select! {
            checkpoint = snapshot.wait_for_portable_stream_waiters(1, 0) => {
                checkpoint.unwrap();
                zero_credit_checkpoints += 1;
            }
            result = &mut sending => {
                panic!("sender completed before the zero-credit checkpoint: {result:?}");
            }
        }
        let expected = format!("{marker}:{index}");
        let response = source_context
            .try_native::<GeneratedStreamControl>()
            .unwrap()
            .invoke(GeneratedEchoRequest {
                text: "grant".into(),
                suffix: vec![3, 2, 1],
            })
            .await
            .unwrap();
        assert_eq!(response.text, expected);
        assert_eq!(response.bytes, vec![3, 2, 1]);
        let sent = sending.await.unwrap().unwrap();
        assert_eq!(sent.text, expected);
        observed.push(response.text);
        if let Some(previous) = &destination_bytes {
            assert_eq!(previous, &sent.bytes);
        } else {
            destination_bytes = Some(sent.bytes);
        }
    }
    MatrixWasmStreamResult {
        destination: MatrixProtocolObservation::decode_wasm_destination(
            &destination_bytes.unwrap(),
            zero_credit_checkpoints,
            observed.len(),
        ),
        items: observed,
    }
}

fn assert_matrix_v8_zero(executor: &V8ActorExecutor) -> bool {
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.live_domains(), 0);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_domain_leases(), 0);
    assert!(!snapshot.owner_lease_live());
    assert_eq!(snapshot.live_context_handles(), 0);
    assert_eq!(snapshot.live_foreign_contexts(), 0);
    assert_eq!(snapshot.live_portable_providers(), 0);
    assert_eq!(snapshot.live_portable_invocations(), 0);
    assert_eq!(snapshot.live_capability_owned(), 0);
    assert_eq!(snapshot.live_capability_refs(), 0);
    assert_eq!(snapshot.live_capability_senders(), 0);
    assert_eq!(snapshot.live_capability_receivers(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
    snapshot.live_domains() == 0
        && snapshot.live_instances() == 0
        && snapshot.live_portable_invocations() == 0
        && snapshot.live_capability_owned() == 0
        && snapshot.live_capability_refs() == 0
        && snapshot.live_capability_senders() == 0
        && snapshot.live_capability_receivers() == 0
}

fn matrix_v8_observation(executor: &V8ActorExecutor) -> MatrixProtocolObservation {
    let snapshot = executor.snapshot();
    let value = &snapshot.last_trace().unwrap()["portableCapabilityMatrixObservation"];
    let counter = |name: &str| {
        value[name]
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .unwrap_or_else(|| panic!("invalid V8 matrix counter {name}"))
    };
    assert_eq!(counter("futurePending"), 0);
    MatrixProtocolObservation {
        owner_transfers: counter("ownerTransfers"),
        borrowed_calls: counter("borrowedCalls"),
        payload_validations: counter("payloadValidations"),
        callback_entry_receipt: value["callbackReceipt"].as_str().unwrap().to_owned(),
        futures_settled: counter("futuresSettled"),
        zero_credit_checkpoints: counter("zeroCreditCheckpoints"),
        ordered_items: counter("orderedItems"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatrixLanguage {
    Rust,
    V8,
    Wasm,
}

impl MatrixLanguage {
    const ALL: [Self; 3] = [Self::Rust, Self::V8, Self::Wasm];

    fn label(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::V8 => "v8",
            Self::Wasm => "wasm",
        }
    }
}

#[derive(Clone)]
struct MatrixLoadedTarget {
    context: Context,
}

struct MatrixCapturedNative<P: Plugin> {
    inner: P,
    target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
}

impl<P: Plugin + Sync> Plugin for MatrixCapturedNative<P>
where
    P::Input: Sync,
{
    type Config = P::Config;
    type Input = P::Input;
    type PrepareError = P::PrepareError;
    type ApplyError = P::ApplyError;

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        self.inner.prepare(config)
    }

    async fn apply(&self, context: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        self.target.lock().replace(MatrixLoadedTarget {
            context: context.clone(),
        });
        self.inner.apply(context, input).await
    }
}

struct MatrixCapturedForeign<E: PluginExecutor> {
    inner: ForeignPlugin<E>,
    target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
}

impl<E: PluginExecutor> Plugin for MatrixCapturedForeign<E>
where
    E::Definition: Sync,
{
    type Config = E::Config;
    type Input = PreparedForeignDefinition<E::Definition>;
    type PrepareError = E::Error;
    type ApplyError = ForeignPluginError<E::Error>;

    fn runtime_domain_shutdown(&self) -> Option<cordis_core::RuntimeDomainShutdown> {
        self.inner.runtime_domain_shutdown()
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        self.inner.prepare(config)
    }

    async fn apply(&self, context: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        self.target.lock().replace(MatrixLoadedTarget {
            context: context.clone(),
        });
        self.inner.apply(context, input).await
    }
}

fn matrix_identity(key: &str, language: MatrixLanguage) -> PreparedTargetIdentity {
    let (package, artifact, entrypoint, graph, executor, abi) = match language {
        MatrixLanguage::Rust => (
            "cordis-capability-matrix-native",
            Sha256Digest::of(include_bytes!("../../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs")),
            "generated_echo.rs",
            Sha256Digest::of(b"generated-native-capability"),
            "rust-native",
            "cordis-portable@1",
        ),
        MatrixLanguage::V8 => (
            "@cordis/exact-js-capability",
            Sha256Digest::of(include_bytes!("../../../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs")),
            "generated-echo.mjs",
            Sha256Digest::of(include_bytes!("../../../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs")),
            "v8-actor",
            "cordis-js-v8@1",
        ),
        MatrixLanguage::Wasm => (
            "@cordis/fixture-rust-component",
            Sha256Digest::of(RUST),
            "rust-guest.component.wasm",
            component_import_graph::digest(),
            "wasmtime-component",
            BASE_WORLD,
        ),
    };
    PreparedTargetIdentity::new(
            key,
            package,
            Some("1.0.0"),
            artifact,
            entrypoint,
            graph,
            executor,
            abi,
            "generated-portable-capability",
            "trusted-host",
        )
    .unwrap()
}

fn matrix_config(cell: usize, role: &str, language: MatrixLanguage, key: &str) -> Value {
    json!({
        "schema": "cordis.portable.capability-matrix.v1",
        "cell": cell,
        "role": role,
        "language": language.label(),
        "key": key,
    })
}

fn validate_matrix_request(
    request: PluginRequest<'_>,
    expected: &Value,
) -> Result<(), TargetFailure> {
    if request.resolve_key() == expected["key"].as_str().unwrap() && request.config() == expected {
        Ok(())
    } else {
        Err(TargetFailure::new(
            TargetPhase::OccurrenceConfig,
            "capability matrix target requires its exact generated occurrence configuration",
        )
        .unwrap())
    }
}

fn matrix_entry(
    plan: &mut LoadPlanBuilder,
    parent: Option<EntryId>,
    key: &str,
    realm: &str,
    config: Value,
    required_service: Option<&str>,
) -> EntryId {
    let mut entry = PluginEntry::new(config);
    entry.key = Some(key.into());
    if let Some(service) = required_service {
        entry.inject.push(InjectEntry::Required(service.into()));
    }
    for service in [
        GeneratedEcho::service_name().as_str(),
        GeneratedStreamControl::service_name().as_str(),
        GeneratedCallbackLedger::service_name().as_str(),
        CapabilityTrigger::service_name().as_str(),
        WasmOutputService::NAME,
    ] {
        entry.isolate.push(IsolateEntry {
            service: service.into(),
            policy: RealmPolicy::Shared {
                label: realm.into(),
            },
        });
    }
    plan.add_plugin(parent.as_ref(), entry).unwrap()
}

fn matrix_spawned(outcome: &LoadOutcome, id: &EntryId) -> cordis_core::FiberHandle {
    match outcome.entry(id).unwrap() {
        EntryOutcome::Spawned { fiber_handle, .. } => fiber_handle.clone(),
        other => panic!("matrix target did not spawn: {other:?}"),
    }
}

pub(crate) struct MatrixCell {
    source: MatrixLanguage,
    destination: MatrixLanguage,
    source_id: EntryId,
    provider_id: EntryId,
    controller_id: Option<EntryId>,
    provider_target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
    source_target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
    source_capture: Arc<ForeignContextCapture>,
    source_identity: String,
    callback_ledger: Arc<Mutex<Vec<MatrixCallbackEntry>>>,
    retained: Arc<NativeMatrixRetained>,
    source_v8: Option<Arc<V8ActorExecutor>>,
    provider_v8: Option<Arc<V8ActorExecutor>>,
    controller_v8: Option<Arc<V8ActorExecutor>>,
    source_wasm: Option<Arc<WasmExecutor>>,
    provider_wasm: Option<Arc<WasmExecutor>>,
    controller_wasm: Option<Arc<WasmExecutor>>,
}

pub(crate) struct MatrixAssertionReceipt {
    source: &'static str,
    destination: &'static str,
    assertions: Vec<MatrixAssertionFact>,
}

struct MatrixAssertionFact {
    assertion: &'static str,
    fact: &'static str,
    source: &'static str,
}

impl MatrixAssertionReceipt {
    fn new(source: MatrixLanguage, destination: MatrixLanguage) -> Self {
        Self {
            source: source.label(),
            destination: destination.label(),
            assertions: Vec::new(),
        }
    }

    fn prove(
        &mut self,
        assertion: &'static str,
        fact: &'static str,
        source: &'static str,
        passed: bool,
    ) {
        assert!(
            passed,
            "{}->{} failed {assertion}",
            self.source, self.destination
        );
        assert!(
            !self
                .assertions
                .iter()
                .any(|item| item.assertion == assertion),
            "duplicate {assertion}"
        );
        assert!(
            !self.assertions.iter().any(|item| item.fact == fact),
            "aliased evidence fact {fact}"
        );
        self.assertions.push(MatrixAssertionFact {
            assertion,
            fact,
            source,
        });
    }
}

fn matrix_captured_v8(
    executor: Arc<V8ActorExecutor>,
    id: String,
    config: V8GuestConfig,
    target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
) -> PreparedPlugin {
    let plugin = MatrixCapturedForeign {
        inner: ForeignPlugin::new(id, executor),
        target,
    };
    let input = plugin.prepare(config).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn matrix_captured_wasm(
    executor: Arc<WasmExecutor>,
    id: String,
    command: &'static str,
    source_identity: Option<String>,
    target: Arc<Mutex<Option<MatrixLoadedTarget>>>,
) -> PreparedPlugin {
    let plugin = MatrixCapturedForeign {
        inner: ForeignPlugin::new(id, executor),
        target,
    };
    let input = plugin
        .prepare(WasmPluginConfig {
            bytes: Arc::from(RUST),
            plugin_id: "cordis.fixture.rust".into(),
            world: BASE_WORLD.into(),
            value_schema: VALUE_PACKET_SCHEMA.into(),
            operations: support::fixture_operations("cordis.fixture.rust"),
            initial_config: WasmValuePacket {
                root: 0,
                nodes: std::iter::once(WasmValueNode::Text(command.into()))
                    .chain(source_identity.into_iter().map(WasmValueNode::Text))
                    .collect(),
                resources: vec![],
            },
            control: None,
        })
        .unwrap();
    PreparedPlugin::from_input(plugin, input)
}
