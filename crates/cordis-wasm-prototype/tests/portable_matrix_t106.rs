//! One catalog, plan, runtime and semantic assertion set for all nine real
//! portable Service provider/consumer permutations.

#[path = "support/mod.rs"]
mod support;

use cordis_core::event::{QueryOutcome, Routing};
use cordis_core::observation::ServicePublicationId;
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableServiceFailure, PortableValueNode, ServiceName,
    ValuePacket,
};
use cordis_core::{Context, FiberHandle, FiberState, Plugin, PreparedPlugin, Service};
use cordis_executor::{
    ForeignPlugin, ForeignPluginError, NativePortableCallError, NativePortableCodecError,
    NativePortableContextExt, NativePortableService, NativePortableServiceRef, PluginExecutor,
    PreparedForeignDefinition,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_loader::outcome::{EntryOutcome, LoadOutcome, LoaderFailure};
use cordis_loader::package_catalog::{
    PreparedTargetCatalog, PreparedTargetCatalogBuilder, PreparedTargetIdentity,
    PreparedTargetSpec, Sha256Digest, TargetFailure, TargetPhase,
};
use cordis_loader::plan::{InjectEntry, IsolateEntry, RealmPolicy};
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode as WasmValueNode, ValuePacket as WasmValuePacket,
    WASMTIME_VERSION, WasmExecutor, WasmOutputService, WasmPluginConfig, WasmQueryEvent,
    WasmResourceSnapshot,
};
use parking_lot::Mutex;
use serde_json::Value;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const RUST_COMPONENT: &[u8] = include_bytes!("fixtures/rust-guest.component.wasm");
#[path = "support/component_import_graph.rs"]
mod component_import_graph;

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

struct WrongEcho;
impl NativePortableService for WrongEcho {
    type Request = ();
    type Response = ();
    fn service_name() -> ServiceName {
        GeneratedEcho::service_name()
    }
    fn contract() -> PortableContract {
        PortableContract::new("cordis.test", "generated", "echo", "1.0.0", [0; 32]).unwrap()
    }
    fn encode_request(_: ()) -> Result<ValuePacket, NativePortableCodecError> {
        unreachable!()
    }
    fn decode_request(_: ValuePacket) -> Result<(), NativePortableCodecError> {
        unreachable!()
    }
    fn encode_response(_: ()) -> Result<ValuePacket, NativePortableCodecError> {
        unreachable!()
    }
    fn decode_response(_: ValuePacket) -> Result<(), NativePortableCodecError> {
        unreachable!()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Language {
    Rust,
    JavaScript,
    Wasm,
}
impl Language {
    const ALL: [Self; 3] = [Self::Rust, Self::JavaScript, Self::Wasm];

    fn label(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::JavaScript => "javascript",
            Self::Wasm => "wasm",
        }
    }
}

#[derive(Debug)]
struct SemanticEvidence {
    success_text: String,
    success_bytes: Vec<u8>,
    domain_code: String,
    domain_message: String,
    mismatch_kind: String,
    stale_kind: String,
    replacement_text: String,
    replacement_bytes: Vec<u8>,
    initial_occurrence: ServicePublicationId,
    replacement_occurrence: ServicePublicationId,
}

fn expected_text(provider: Language, input: &str) -> String {
    match provider {
        Language::Rust => format!("{input}:matrix-native"),
        Language::JavaScript => format!("{input}:matrix-js"),
        Language::Wasm => format!("{input}!"),
    }
}

fn expected_domain(provider: Language) -> (&'static str, &'static str) {
    match provider {
        Language::Rust => (
            "echo/native-refused",
            "native provider rejected the request",
        ),
        Language::JavaScript => ("echo/rejected", "domain request rejected by matrix-js"),
        Language::Wasm => ("echo/wasm-refused", "requested Wasm provider failure"),
    }
}

fn assert_semantic_set(
    provider: Language,
    consumer: Language,
    evidence: &SemanticEvidence,
    terminal_zero: bool,
) {
    let input = match consumer {
        Language::Rust => "rust",
        Language::JavaScript => "v8",
        Language::Wasm => "from-wasm",
    };
    let (code, message) = expected_domain(provider);
    assert_eq!(evidence.success_text, expected_text(provider, input));
    assert_eq!(evidence.success_bytes, [3, 2, 1]);
    assert_eq!(evidence.domain_code, code);
    assert_eq!(evidence.domain_message, message);
    assert_eq!(evidence.mismatch_kind, "contractMismatch");
    assert_eq!(evidence.stale_kind, "staleOccurrence");
    assert_eq!(evidence.replacement_text, expected_text(provider, input));
    assert_eq!(evidence.replacement_bytes, [3, 2, 1]);
    assert_ne!(
        evidence.initial_occurrence, evidence.replacement_occurrence,
        "{provider:?}->{consumer:?} reused the withdrawn publication occurrence"
    );
    assert!(terminal_zero, "{provider:?}->{consumer:?} leaked");
}

struct NativeProvider {
    calls: Arc<AtomicUsize>,
    label: String,
    pending_consumer: Option<Arc<Mutex<Option<cordis_core::FiberId>>>>,
}
impl Plugin for NativeProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        if let Some(pending) = &self.pending_consumer {
            let mut pending = pending.lock();
            if pending.is_none() {
                let snapshot = context.runtime_snapshot();
                let mut pending_for_echo = snapshot.fibers().iter().filter(|fiber| {
                    fiber.state() == FiberState::Pending
                        && fiber.missing_services() == [GeneratedEcho::service_name().as_str()]
                });
                let consumer = pending_for_echo
                    .next()
                    .expect("consumer must be pending before publication");
                assert!(pending_for_echo.next().is_none());
                *pending = Some(consumer.id().clone());
            }
        }
        let calls = Arc::clone(&self.calls);
        let label = self.label.clone();
        let _publication = context.provide_native::<GeneratedEcho, _, _>(move |request| {
            calls.fetch_add(1, Ordering::SeqCst);
            let label = label.clone();
            async move {
                if matches!(request.text.as_str(), "domain" | "fail-wasm") {
                    return Err(PortableServiceFailure {
                        code: "echo/native-refused".into(),
                        message: "native provider rejected the request".into(),
                        receipt: None,
                    });
                }
                Ok::<_, PortableServiceFailure>(GeneratedEchoResponse {
                    text: format!("{}:{label}", request.text),
                    bytes: request.suffix.into_iter().rev().collect(),
                })
            }
        })?;
        Ok(())
    }
}

struct NativeConsumer {
    reference: Arc<Mutex<Option<NativePortableServiceRef<GeneratedEcho>>>>,
}

struct NativeMismatch;
impl Plugin for NativeMismatch {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        let _ = context.try_native::<WrongEcho>()?;
        Ok(())
    }
}
impl Plugin for NativeConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        self.reference
            .lock()
            .replace(context.try_native::<GeneratedEcho>()?);
        Ok(())
    }
}

#[derive(Clone)]
struct LoadedTarget {
    context: Context,
    fiber: FiberHandle,
}

struct CapturedForeign<E: PluginExecutor> {
    inner: ForeignPlugin<E>,
    target: Arc<Mutex<Option<LoadedTarget>>>,
    child_scope: bool,
}

impl<E: PluginExecutor> Plugin for CapturedForeign<E>
where
    E::Definition: Sync,
{
    type Config = E::Config;
    type Input = PreparedForeignDefinition<E::Definition>;
    type PrepareError = E::Error;
    type ApplyError = ForeignPluginError<E::Error>;

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        self.inner.prepare(config)
    }

    async fn apply(&self, context: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        let context = if self.child_scope {
            context.with_child_scope()
        } else {
            context
        };
        self.target.lock().replace(LoadedTarget {
            fiber: cordis_core::__internal::foreign_context_fiber_handle(&context),
            context: context.clone(),
        });
        self.inner.apply(context, input).await
    }
}

struct CapturedNative<P: Plugin> {
    inner: P,
    target: Arc<Mutex<Option<LoadedTarget>>>,
}

impl<P: Plugin + Sync> Plugin for CapturedNative<P>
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
        self.target.lock().replace(LoadedTarget {
            fiber: cordis_core::__internal::foreign_context_fiber_handle(&context),
            context: context.clone(),
        });
        self.inner.apply(context, input).await
    }
}

fn prepared_wasm(executor: Arc<WasmExecutor>, id: &'static str, command: String) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(id, executor);
    let input = plugin
        .prepare(WasmPluginConfig {
            bytes: Arc::from(RUST_COMPONENT),
            plugin_id: "cordis.fixture.rust".into(),
            world: BASE_WORLD.into(),
            value_schema: VALUE_PACKET_SCHEMA.into(),
            operations: support::fixture_operations("cordis.fixture.rust"),
            initial_config: WasmValuePacket {
                root: 0,
                nodes: vec![WasmValueNode::Text(command)],
                resources: vec![],
            },
            control: None,
        })
        .unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn v8(executor: &Arc<V8ActorExecutor>, id: &'static str, config: V8GuestConfig) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(id, Arc::clone(executor));
    let input = Plugin::prepare(&plugin, config).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn captured_wasm(
    executor: Arc<WasmExecutor>,
    id: String,
    command: String,
    target: Arc<Mutex<Option<LoadedTarget>>>,
) -> PreparedPlugin {
    let plugin = CapturedForeign {
        inner: ForeignPlugin::new(id, executor),
        target,
        child_scope: true,
    };
    let input = plugin
        .prepare(WasmPluginConfig {
            bytes: Arc::from(RUST_COMPONENT),
            plugin_id: "cordis.fixture.rust".into(),
            world: BASE_WORLD.into(),
            value_schema: VALUE_PACKET_SCHEMA.into(),
            operations: support::fixture_operations("cordis.fixture.rust"),
            initial_config: WasmValuePacket {
                root: 0,
                nodes: vec![WasmValueNode::Text(command)],
                resources: vec![],
            },
            control: None,
        })
        .unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn captured_v8(
    executor: Arc<V8ActorExecutor>,
    id: String,
    config: V8GuestConfig,
    target: Arc<Mutex<Option<LoadedTarget>>>,
) -> PreparedPlugin {
    let plugin = CapturedForeign {
        inner: ForeignPlugin::new(id, executor),
        target,
        child_scope: false,
    };
    let input = plugin.prepare(config).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

async fn native_consumer_evidence(
    provider: &LoadedTarget,
    consumer: &LoadedTarget,
    captured: &Arc<Mutex<Option<NativePortableServiceRef<GeneratedEcho>>>>,
) -> SemanticEvidence {
    let initial_occurrence = portable_occurrence(provider);
    let mismatch_kind = match consumer.context.try_native::<WrongEcho>() {
        Err(PortableServiceError::ContractMismatch { .. }) => "contractMismatch",
        other => panic!("expected contract mismatch, got {other:?}"),
    };
    let reference = captured.lock().take().unwrap();
    let success = reference
        .invoke(GeneratedEchoRequest {
            text: "rust".into(),
            suffix: vec![1, 2, 3],
        })
        .await
        .unwrap();
    let domain = reference
        .invoke(GeneratedEchoRequest {
            text: "domain".into(),
            suffix: vec![],
        })
        .await
        .unwrap_err();
    let NativePortableCallError::Core(PortableServiceError::Provider(domain)) = domain else {
        panic!("provider error flattened")
    };
    provider.fiber.restart().await.unwrap();
    let replacement_occurrence = portable_occurrence(provider);
    let stale_kind = match reference
        .invoke(GeneratedEchoRequest {
            text: "stale".into(),
            suffix: vec![],
        })
        .await
    {
        Err(NativePortableCallError::Core(PortableServiceError::StaleOccurrence { .. })) => {
            "staleOccurrence"
        }
        other => panic!("expected stale occurrence, got {other:?}"),
    };
    consumer.fiber.restart().await.unwrap();
    let replacement_reference = captured.lock().take().unwrap();
    let replacement = replacement_reference
        .invoke(GeneratedEchoRequest {
            text: "rust".into(),
            suffix: vec![1, 2, 3],
        })
        .await
        .unwrap();
    SemanticEvidence {
        success_text: success.text,
        success_bytes: success.bytes,
        domain_code: domain.code,
        domain_message: domain.message,
        mismatch_kind: mismatch_kind.into(),
        stale_kind: stale_kind.into(),
        replacement_text: replacement.text,
        replacement_bytes: replacement.bytes,
        initial_occurrence,
        replacement_occurrence,
    }
}

fn trace_evidence(trace: &Value) -> (String, Vec<u8>, String, String) {
    (
        trace["portable"]["text"].as_str().unwrap().to_owned(),
        trace["portable"]["bytes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| u8::try_from(value.as_u64().unwrap()).expect("V8 response byte"))
            .collect(),
        trace["providerError"]["code"].as_str().unwrap().to_owned(),
        trace["providerError"]["message"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

async fn javascript_consumer_evidence(
    consumer: &LoadedTarget,
    executor: &Arc<V8ActorExecutor>,
    initial_occurrence: ServicePublicationId,
    replacement_occurrence: ServicePublicationId,
) -> SemanticEvidence {
    let mismatch_kind = executor.snapshot().last_trace().unwrap()["mismatch"]["kind"]
        .as_str()
        .expect("V8 mismatch kind")
        .to_owned();
    let snapshot = executor.snapshot();
    let first = snapshot
        .completed_traces()
        .iter()
        .find(|trace| trace["portable"].is_object())
        .unwrap_or_else(|| panic!("missing portable trace: {snapshot:#?}"));
    let (success_text, success_bytes, domain_code, domain_message) = trace_evidence(first);
    let stale_kind = snapshot
        .completed_traces()
        .iter()
        .find_map(|trace| trace["stale"]["kind"].as_str())
        .expect("V8 retained reference must report staleness")
        .to_owned();
    consumer.fiber.restart().await.unwrap();
    let replacement = executor.snapshot().last_trace().cloned().unwrap();
    let (replacement_text, replacement_bytes, _, _) = trace_evidence(&replacement);
    SemanticEvidence {
        success_text,
        success_bytes,
        domain_code,
        domain_message,
        mismatch_kind,
        stale_kind,
        replacement_text,
        replacement_bytes,
        initial_occurrence,
        replacement_occurrence,
    }
}

fn wasm_output(context: &Context) -> (String, Vec<u8>) {
    let output = context.try_service::<WasmOutputService>().unwrap();
    let Some(WasmValueNode::Text(text)) = output.0.nodes.get(1) else {
        panic!("missing text")
    };
    let Some(WasmValueNode::Bytes(bytes)) = output.0.nodes.get(2) else {
        panic!("missing bytes")
    };
    (text.clone(), bytes.clone())
}
async fn wasm_query(context: &Context, marker: &str) -> String {
    let outcome = context
        .query::<WasmQueryEvent>(
            Routing::Scoped(context.scope()),
            WasmValuePacket {
                root: 0,
                nodes: vec![WasmValueNode::Text(marker.into())],
                resources: vec![],
            },
        )
        .await
        .unwrap();
    let QueryOutcome::Answer(WasmValuePacket { nodes, .. }) = outcome else {
        panic!("unanswered")
    };
    let Some(WasmValueNode::Text(text)) = nodes.first() else {
        panic!("missing marker")
    };
    text.clone()
}
async fn wasm_consumer_evidence(
    provider: &LoadedTarget,
    consumer: &LoadedTarget,
    mismatch: &LoadedTarget,
) -> SemanticEvidence {
    let initial_occurrence = portable_occurrence(provider);
    let mismatch_output = mismatch.context.try_service::<WasmOutputService>().unwrap();
    let [
        WasmValueNode::Fields(fields),
        WasmValueNode::Text(mismatch_kind),
        WasmValueNode::Text(service),
    ] = mismatch_output.0.nodes.as_slice()
    else {
        panic!("generated Component mismatch receipt has the wrong shape")
    };
    assert_eq!(fields, &[("kind".into(), 1), ("service".into(), 2)]);
    assert_eq!(service, GeneratedEcho::service_name().as_str());
    let (success_text, success_bytes) = wasm_output(&consumer.context);
    let domain = wasm_query(&consumer.context, "domain-error").await;
    let domain = domain.strip_prefix("provider:").unwrap();
    let (domain_code, domain_message) = domain.split_once(':').unwrap();
    provider.fiber.restart().await.unwrap();
    let replacement_occurrence = portable_occurrence(provider);
    let stale_marker = wasm_query(&consumer.context, "stale").await;
    let stale_kind = match stale_marker.as_str() {
        "portable:stale-occurrence" => "staleOccurrence",
        other => panic!("unexpected Wasm stale marker: {other}"),
    };
    consumer.fiber.restart().await.unwrap();
    let (replacement_text, replacement_bytes) = wasm_output(&consumer.context);
    SemanticEvidence {
        success_text,
        success_bytes,
        domain_code: domain_code.into(),
        domain_message: domain_message.into(),
        mismatch_kind: mismatch_kind.clone(),
        stale_kind: stale_kind.into(),
        replacement_text,
        replacement_bytes,
        initial_occurrence,
        replacement_occurrence,
    }
}

async fn close_v8(executor: Arc<V8ActorExecutor>) -> bool {
    executor.release_owner_lease().await.unwrap();
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.live_foreign_contexts(), 0);
    assert_eq!(snapshot.live_portable_invocations(), 0);
    assert_eq!(snapshot.live_portable_providers(), 0);
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
    snapshot.terminal() == V8ActorTerminal::Closed
        && snapshot.live_instances() == 0
        && snapshot.live_foreign_contexts() == 0
        && snapshot.live_portable_invocations() == 0
        && snapshot.live_portable_providers() == 0
        && snapshot.live_isolate_handles() == 0
        && snapshot.unjoined_actor_threads() == 0
}

fn identity(
    key: &str,
    package: &str,
    artifact: Sha256Digest,
    entrypoint: &str,
    graph: Sha256Digest,
    executor: &str,
    abi: &str,
    profile: &str,
) -> PreparedTargetIdentity {
    PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: key,
        package_name: package,
        package_version: Some("1.0.0"),
        artifact_sha256: artifact,
        entrypoint,
        module_graph_sha256: Some(graph),
        executor_id: executor,
        executor_abi: abi,
        semantic_profile: profile,
        environment_profile: "trusted-host",
    }).unwrap()
}
struct CellGraph {
    provider: Language,
    consumer: Language,
    provider_target: Arc<Mutex<Option<LoadedTarget>>>,
    consumer_target: Arc<Mutex<Option<LoadedTarget>>>,
    mismatch_target: Arc<Mutex<Option<LoadedTarget>>>,
    native_reference: Arc<Mutex<Option<NativePortableServiceRef<GeneratedEcho>>>>,
    provider_calls: Arc<AtomicUsize>,
    provider_js: Option<Arc<V8ActorExecutor>>,
    consumer_js: Option<Arc<V8ActorExecutor>>,
    provider_wasm: Option<Arc<WasmExecutor>>,
    consumer_wasm: Option<Arc<WasmExecutor>>,
    checkpoint: Option<cordis_js_exact_prototype::V8ActorBarrier>,
    pending_consumer: Option<Arc<Mutex<Option<cordis_core::FiberId>>>>,
    retained_occurrence: Arc<Mutex<Option<ServicePublicationId>>>,
    replacement_occurrence: Arc<Mutex<Option<ServicePublicationId>>>,
    pending_id: Option<cordis_loader::EntryId>,
    provider_id: cordis_loader::EntryId,
    consumer_id: cordis_loader::EntryId,
    mismatch_id: cordis_loader::EntryId,
}

fn add_entry(
    plan: &mut LoadPlanBuilder,
    key: &str,
    realm: &str,
    output_realm: &str,
    config: Value,
) -> cordis_loader::EntryId {
    plan.add_plugin(None, matrix_entry(key, realm, output_realm, config))
        .unwrap()
}

fn matrix_entry(key: &str, realm: &str, output_realm: &str, config: Value) -> PluginEntry {
    let mut entry = PluginEntry::new(config);
    entry.key = Some(key.into());
    entry.isolate.push(IsolateEntry {
        service: GeneratedEcho::service_name().as_str().into(),
        policy: RealmPolicy::Shared {
            label: realm.into(),
        },
    });
    entry.isolate.push(IsolateEntry {
        service: WasmOutputService::NAME.into(),
        policy: RealmPolicy::Shared {
            label: output_realm.into(),
        },
    });
    entry
}

fn target_identity(key: &str, language: Language) -> PreparedTargetIdentity {
    match language {
        Language::Rust => identity(
            key,
            "cordis-matrix-native",
            Sha256Digest::of(include_bytes!(
                "../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs"
            )),
            "generated_echo.rs",
            Sha256Digest::of(b"generated-native-echo"),
            "rust-native",
            "cordis-portable@1",
            "generated-portable",
        ),
        Language::JavaScript => identity(
            key,
            "@cordis/exact-js-portable",
            Sha256Digest::of(include_bytes!(
                "../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs"
            )),
            "generated-echo.mjs",
            Sha256Digest::of(include_bytes!(
                "../../cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs"
            )),
            "v8-actor",
            "cordis-js-v8@1",
            "generated-portable",
        ),
        Language::Wasm => identity(
            key,
            "@cordis/fixture-rust-component",
            Sha256Digest::of(RUST_COMPONENT),
            "rust-guest.component.wasm",
            component_import_graph::digest(),
            &format!("wasmtime-component@{WASMTIME_VERSION}"),
            BASE_WORLD,
            "component-trusted-host",
        ),
    }
}

fn spawned(outcome: &LoadOutcome, id: &cordis_loader::EntryId) -> FiberHandle {
    match outcome.entry(id).unwrap() {
        EntryOutcome::Spawned { fiber_handle, .. } => fiber_handle.clone(),
        other => panic!("expected spawned matrix target: {other:?}"),
    }
}

fn matrix_config(cell: usize, role: &str, language: Language, key: &str) -> Value {
    let behavior = match (role, language) {
        ("provider", Language::Rust) => "matrix-native",
        ("provider", Language::JavaScript) => "matrix-js",
        ("provider", Language::Wasm) => "portable-provide",
        ("consumer", Language::Wasm) => "portable-consume",
        ("mismatch", Language::Wasm) => "portable-consume-mismatch",
        ("consumer", _) => "portable-consume",
        ("mismatch", _) => "portable-contract-mismatch",
        _ => unreachable!("matrix roles are closed"),
    };
    serde_json::json!({
        "schema": "cordis.portable.matrix.v1",
        "cell": cell,
        "role": role,
        "language": language.label(),
        "key": key,
        "behavior": behavior,
    })
}

fn validate_matrix_config(
    request: &PluginRequest<'_>,
    expected: &Value,
) -> Result<Value, TargetFailure> {
    if request.resolve_key() != expected["key"].as_str().unwrap() || request.config() != expected {
        return Err(TargetFailure::new(
            TargetPhase::OccurrenceConfig,
            format!(
                "matrix target `{}` requires its exact generated occurrence configuration",
                request.resolve_key()
            ),
        )
        .unwrap());
    }
    Ok(request.config().clone())
}

fn config_behavior(config: &Value) -> &str {
    config["behavior"]
        .as_str()
        .expect("validated matrix behavior is text")
}

fn portable_occurrence(target: &LoadedTarget) -> ServicePublicationId {
    target
        .context
        .runtime_snapshot()
        .services()
        .iter()
        .find(|service| {
            service.service() == GeneratedEcho::service_name().as_str()
                && *service.provider() == target.fiber.id()
                && service.visible()
        })
        .unwrap_or_else(|| {
            panic!(
                "missing portable occurrence for provider {:?}",
                target.fiber.id()
            )
        })
        .id()
        .clone()
}

async fn assert_real_target_rejects_corrupt_config(
    catalog: &PreparedTargetCatalog,
    key: &str,
    realm: &str,
    valid: &Value,
) {
    let mut plan = LoadPlanBuilder::new();
    let mut corrupt = valid.clone();
    corrupt["schema"] = Value::String("cordis.portable.matrix.corrupt".into());
    let id = add_entry(&mut plan, key, realm, realm, corrupt);
    let root = Context::new();
    let outcome = plan.finish().unwrap().load(&root, catalog).await;
    match outcome.entry(&id).unwrap() {
        EntryOutcome::Failed {
            failure: LoaderFailure::Resolver(failure),
            ..
        } => assert!(
            failure.diagnostic().contains("phase=occurrence-config"),
            "unexpected resolver failure: {failure}"
        ),
        other => panic!("real matrix target admitted corrupt configuration: {other:?}"),
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

pub(crate) struct ServiceMatrix(Vec<CellGraph>);

pub(crate) fn register_service_matrix(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
) -> ServiceMatrix {
    let mut cells = Vec::new();
    let mut ordinal = 0;

    for provider in Language::ALL {
        for consumer in Language::ALL {
            ordinal += 1;
            let realm = format!("matrix-cell-{ordinal}");
            let provider_key = format!("matrix/{ordinal}/provider");
            let consumer_key = format!("matrix/{ordinal}/consumer");
            let mismatch_key = format!("matrix/{ordinal}/mismatch");
            let provider_config = matrix_config(ordinal, "provider", provider, &provider_key);
            let consumer_config = matrix_config(ordinal, "consumer", consumer, &consumer_key);
            let mismatch_config = matrix_config(ordinal, "mismatch", consumer, &mismatch_key);
            let provider_target = Arc::new(Mutex::new(None));
            let consumer_target = Arc::new(Mutex::new(None));
            let mismatch_target = Arc::new(Mutex::new(None));
            let native_reference = Arc::new(Mutex::new(None));
            let provider_calls = Arc::new(AtomicUsize::new(0));
            let mut provider_js = None;
            let mut consumer_js = None;
            let mut provider_wasm = None;
            let mut consumer_wasm = None;
            let mut checkpoint = None;
            let pending_consumer = (ordinal == 1).then(|| Arc::new(Mutex::new(None)));

            match provider {
                Language::Rust => {
                    let target = Arc::clone(&provider_target);
                    let expected = provider_config.clone();
                    let pending = pending_consumer.clone();
                    let calls = Arc::clone(&provider_calls);
                    catalog
                        .add_ready(
                            target_identity(&provider_key, provider),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(PreparedPlugin::from_input(
                                    CapturedNative {
                                        inner: NativeProvider {
                                            calls: Arc::clone(&calls),
                                            label: config_behavior(&config).to_owned(),
                                            pending_consumer: pending.clone(),
                                        },
                                        target: Arc::clone(&target),
                                    },
                                    (),
                                ))
                            },
                        )
                        .unwrap();
                }
                Language::JavaScript => {
                    let domain =
                        V8CompatibilityDomainId::new(format!("matrix/{ordinal}/provider")).unwrap();
                    let executor = Arc::new(
                        V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap(),
                    );
                    provider_js = Some(Arc::clone(&executor));
                    let target = Arc::clone(&provider_target);
                    let key = provider_key.clone();
                    let expected = provider_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&provider_key, provider),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(captured_v8(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    V8GuestConfig::portable_service_provider(
                                        domain.clone(),
                                        config_behavior(&config),
                                    ),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
                Language::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    provider_wasm = Some(Arc::clone(&executor));
                    let target = Arc::clone(&provider_target);
                    let key = provider_key.clone();
                    let expected = provider_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&provider_key, provider),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(captured_wasm(
                                    Arc::clone(&executor),
                                    key.clone(),
                                    config_behavior(&config).to_owned(),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                }
            }

            match consumer {
                Language::Rust => {
                    let target = Arc::clone(&consumer_target);
                    let reference = Arc::clone(&native_reference);
                    let expected = consumer_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&consumer_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                assert_eq!(config_behavior(&config), "portable-consume");
                                Ok(PreparedPlugin::from_input(
                                    CapturedNative {
                                        inner: NativeConsumer {
                                            reference: Arc::clone(&reference),
                                        },
                                        target: Arc::clone(&target),
                                    },
                                    (),
                                ))
                            },
                        )
                        .unwrap();
                    let expected = mismatch_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&mismatch_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                assert_eq!(config_behavior(&config), "portable-contract-mismatch");
                                Ok(PreparedPlugin::from_input(NativeMismatch, ()))
                            },
                        )
                        .unwrap();
                }
                Language::JavaScript => {
                    let domain =
                        V8CompatibilityDomainId::new(format!("matrix/{ordinal}/consumer")).unwrap();
                    let executor = Arc::new(
                        V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap(),
                    );
                    consumer_js = Some(Arc::clone(&executor));
                    let (guest_config, barrier) =
                        V8GuestConfig::portable_service_consumer_checkpoint(domain.clone());
                    checkpoint = Some(barrier);
                    let target = Arc::clone(&consumer_target);
                    let key = consumer_key.clone();
                    let main_executor = Arc::clone(&executor);
                    let expected = consumer_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&consumer_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                assert_eq!(config_behavior(&config), "portable-consume");
                                Ok(captured_v8(
                                    Arc::clone(&main_executor),
                                    key.clone(),
                                    guest_config.clone(),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                    let mismatch_executor = Arc::clone(&executor);
                    let expected = mismatch_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&mismatch_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                assert_eq!(config_behavior(&config), "portable-contract-mismatch");
                                Ok(v8(
                                    &mismatch_executor,
                                    "matrix/js-mismatch",
                                    V8GuestConfig::portable_service_contract_mismatch(
                                        domain.clone(),
                                    ),
                                ))
                            },
                        )
                        .unwrap();
                }
                Language::Wasm => {
                    let executor = Arc::new(WasmExecutor::new().unwrap());
                    consumer_wasm = Some(Arc::clone(&executor));
                    let target = Arc::clone(&consumer_target);
                    let key = consumer_key.clone();
                    let main_executor = Arc::clone(&executor);
                    let expected = consumer_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&consumer_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(captured_wasm(
                                    Arc::clone(&main_executor),
                                    key.clone(),
                                    config_behavior(&config).to_owned(),
                                    Arc::clone(&target),
                                ))
                            },
                        )
                        .unwrap();
                    let mismatch_executor = Arc::clone(&executor);
                    let mismatch_target_capture = Arc::clone(&mismatch_target);
                    let expected = mismatch_config.clone();
                    catalog
                        .add_ready(
                            target_identity(&mismatch_key, consumer),
                            move |request: PluginRequest<'_>| {
                                let config = validate_matrix_config(&request, &expected)?;
                                Ok(captured_wasm(
                                    Arc::clone(&mismatch_executor),
                                    "matrix/wasm-mismatch".into(),
                                    config_behavior(&config).to_owned(),
                                    Arc::clone(&mismatch_target_capture),
                                ))
                            },
                        )
                        .unwrap();
                }
            }

            let pending_id = pending_consumer.as_ref().map(|_| {
                let key = format!("matrix/{ordinal}/pending");
                let config = matrix_config(ordinal, "consumer", Language::Rust, &key);
                let expected = config.clone();
                catalog
                    .add_ready(
                        target_identity(&key, Language::Rust),
                        move |request: PluginRequest<'_>| {
                            validate_matrix_config(&request, &expected)?;
                            let [InjectEntry::Required(service)] = request.inject() else {
                                return Err(TargetFailure::new(
                                    TargetPhase::OccurrenceConfig,
                                    "pending probe requires one Service",
                                )
                                .unwrap());
                            };
                            assert_eq!(service, GeneratedEcho::service_name().as_str());
                            let target = NativeConsumer {
                                reference: Arc::new(Mutex::new(None)),
                            };
                            Ok(PreparedPlugin::from_input(target, ()).with_inject_overlay(
                                cordis_core::InjectSpec::none().require(service.clone()),
                            ))
                        },
                    )
                    .unwrap();
                let mut entry = matrix_entry(&key, &realm, &realm, config);
                entry.inject.push(InjectEntry::Required(
                    GeneratedEcho::service_name().as_str().into(),
                ));
                plan.add_plugin(None, entry).unwrap()
            });
            let provider_id = add_entry(plan, &provider_key, &realm, &realm, provider_config);
            let consumer_id = add_entry(plan, &consumer_key, &realm, &realm, consumer_config);
            let mismatch_output_realm = format!("{realm}/mismatch-output");
            let mismatch_id = add_entry(
                plan,
                &mismatch_key,
                &realm,
                &mismatch_output_realm,
                mismatch_config,
            );
            cells.push(CellGraph {
                provider,
                consumer,
                provider_target,
                consumer_target,
                mismatch_target,
                native_reference,
                provider_calls,
                provider_js,
                consumer_js,
                provider_wasm,
                consumer_wasm,
                checkpoint,
                pending_consumer,
                retained_occurrence: Arc::new(Mutex::new(None)),
                replacement_occurrence: Arc::new(Mutex::new(None)),
                pending_id,
                provider_id,
                consumer_id,
                mismatch_id,
            });
        }
    }

    ServiceMatrix(cells)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_nine_cells_share_one_catalog_plan_runtime_and_semantic_assertion_set() {
    let root = Context::new();
    let mut catalog = PreparedTargetCatalogBuilder::new();
    let mut plan = LoadPlanBuilder::new();
    let matrix = register_service_matrix(&mut catalog, &mut plan);
    let catalog = Arc::new(catalog.finish());
    assert_eq!(catalog.bindings().len(), 28);
    for (cell, language) in [
        (1, Language::Rust),
        (4, Language::JavaScript),
        (7, Language::Wasm),
    ] {
        let key = format!("matrix/{cell}/provider");
        assert_real_target_rejects_corrupt_config(
            &catalog,
            &key,
            &format!("matrix-cell-{cell}"),
            &matrix_config(cell, "provider", language, &key),
        )
        .await;
    }
    let load_root = root.clone();
    let load_catalog = Arc::clone(&catalog);
    let loading = tokio::spawn(async move {
        plan.finish()
            .unwrap()
            .load(&load_root, &*load_catalog)
            .await
    });
    restart_at_service_checkpoints(&matrix).await;
    let outcome = loading.await.unwrap();
    verify_service_matrix(matrix, &outcome).await;
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

pub(crate) async fn restart_at_service_checkpoints(matrix: &ServiceMatrix) {
    let cells = &matrix.0;
    for cell in cells {
        if let Some(checkpoint) = &cell.checkpoint {
            checkpoint.wait_entered().await;
            let provider_target = cell.provider_target.lock().as_ref().unwrap().clone();
            let provider = provider_target.fiber.clone();
            let provider_generation =
                cordis_core::__internal::capture_foreign_context(&provider_target.context).unwrap();
            cell.retained_occurrence
                .lock()
                .replace(portable_occurrence(&provider_target));
            let restarting = tokio::spawn(async move { provider.restart().await });
            cordis_core::__internal::wait_foreign_generation_closing(&provider_generation).await;
            checkpoint.release();
            restarting.await.unwrap().unwrap();
            cell.replacement_occurrence
                .lock()
                .replace(portable_occurrence(
                    cell.provider_target.lock().as_ref().unwrap(),
                ));
        }
    }
}

pub(crate) fn verify_service_realms(
    matrix: &ServiceMatrix,
    root: &Context,
    catalog: &PreparedTargetCatalog,
    outcome: &LoadOutcome,
    facade_provider: &FiberHandle,
) {
    let snapshot = root.runtime_snapshot();
    let contract = GeneratedEcho::contract();
    let name = GeneratedEcho::service_name();
    let mut realms = std::collections::HashSet::new();
    let mut occurrences = std::collections::HashSet::new();
    for cell in &matrix.0 {
        let EntryOutcome::Spawned {
            fiber_handle,
            resolve_key,
            ..
        } = outcome.entry(&cell.provider_id).unwrap()
        else {
            panic!("missing planned Service provider");
        };
        let binding = catalog.binding(resolve_key).unwrap();
        assert_eq!(
            binding.identity().executor_id(),
            target_identity(resolve_key, cell.provider).executor_id(),
        );
        let provider = cell.provider_target.lock().clone().unwrap();
        let consumer = cell.consumer_target.lock().clone().unwrap();
        let publication = snapshot
            .services()
            .iter()
            .find(|slot| {
                slot.visible()
                    && slot.service() == name.as_str()
                    && slot.provider() == &fiber_handle.id()
            })
            .unwrap();
        assert_eq!(publication.id(), &portable_occurrence(&provider));
        assert!(realms.insert(publication.realm().clone()));
        assert!(occurrences.insert(publication.id().clone()));
        let context = cordis_core::__internal::capture_foreign_context(&consumer.context).unwrap();
        assert!(context.try_portable(&name, &contract).is_ok());
        if cell.provider == Language::Rust && cell.consumer == Language::Rust {
            assert_eq!(cell.provider_calls.load(Ordering::SeqCst), 0);
            let isolated = consumer.context.with_isolated_service(name.as_str());
            let isolated = cordis_core::__internal::capture_foreign_context(&isolated).unwrap();
            assert_eq!(
                isolated.fiber_projection().unwrap().fiber_id(),
                context.fiber_projection().unwrap().fiber_id(),
            );
            assert!(matches!(
                isolated.try_portable(&name, &contract),
                Err(PortableServiceError::Unavailable { service }) if service == name
            ));
            assert_eq!(cell.provider_calls.load(Ordering::SeqCst), 0);
            assert!(matches!(
                consumer.context.try_native::<WrongEcho>(),
                Err(PortableServiceError::ContractMismatch { service }) if service == name
            ));
            assert_eq!(cell.provider_calls.load(Ordering::SeqCst), 0);
        }
    }
    let facade = snapshot
        .services()
        .iter()
        .find(|slot| {
            slot.visible()
                && slot.service() == name.as_str()
                && slot.provider() == &facade_provider.id()
        })
        .expect("unchanged JS provider must publish one explicit portable facade");
    assert!(!occurrences.contains(facade.id()));
    assert!(!realms.contains(facade.realm()));
}

pub(crate) async fn verify_service_matrix(matrix: ServiceMatrix, outcome: &LoadOutcome) {
    let cells = matrix.0;
    let mut t100_cells = Vec::new();
    for cell in &cells {
        let provider = spawned(outcome, &cell.provider_id);
        let consumer = spawned(outcome, &cell.consumer_id);
        assert_eq!(provider.state(), FiberState::Active);
        if let Some(id) = &cell.pending_id {
            let fiber = spawned(outcome, id);
            fiber
                .wait_state(FiberState::Active, std::time::Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(
                cell.pending_consumer.as_ref().unwrap().lock().as_ref(),
                Some(&fiber.id())
            );
            fiber.dispose().await.unwrap();
        }
        assert_eq!(consumer.state(), FiberState::Active);
        assert_eq!(
            cell.provider_target.lock().as_ref().unwrap().fiber.id(),
            provider.id(),
            "provider adapter capability must belong to its LoadOutcome Fiber"
        );
        assert_eq!(
            cell.consumer_target.lock().as_ref().unwrap().fiber.id(),
            consumer.id(),
            "consumer adapter capability must belong to its LoadOutcome Fiber"
        );
        if cell.consumer != Language::Rust {
            assert_eq!(
                spawned(outcome, &cell.mismatch_id).state(),
                FiberState::Active
            );
        } else {
            let Some(EntryOutcome::Failed {
                failure:
                    cordis_loader::outcome::LoaderFailure::Spawn(
                        cordis_core::lifecycle::SpawnError::InitialApply(failure),
                    ),
                ..
            }) = outcome.entry(&cell.mismatch_id)
            else {
                panic!("expected a native initial apply failure");
            };
            assert_eq!(
                failure.kind(),
                cordis_core::lifecycle::PluginFailureKind::ReturnedError
            );
            assert_eq!(
                failure.diagnostic(),
                PortableServiceError::ContractMismatch {
                    service: GeneratedEcho::service_name(),
                }
                .to_string(),
            );
        }
    }

    for cell in &cells {
        let mut provider_target = cell.provider_target.lock().clone().unwrap();
        let mut consumer_target = cell.consumer_target.lock().clone().unwrap();
        let mismatch_target = cell.mismatch_target.lock().clone();
        provider_target.fiber = spawned(outcome, &cell.provider_id);
        consumer_target.fiber = spawned(outcome, &cell.consumer_id);
        let evidence = match cell.consumer {
            Language::Rust => {
                native_consumer_evidence(&provider_target, &consumer_target, &cell.native_reference)
                    .await
            }
            Language::JavaScript => {
                let retained = cell.retained_occurrence.lock().clone().unwrap();
                let replacement = cell.replacement_occurrence.lock().clone().unwrap();
                javascript_consumer_evidence(
                    &consumer_target,
                    cell.consumer_js.as_ref().unwrap(),
                    retained,
                    replacement,
                )
                .await
            }
            Language::Wasm => {
                wasm_consumer_evidence(
                    &provider_target,
                    &consumer_target,
                    mismatch_target.as_ref().unwrap(),
                )
                .await
            }
        };
        for id in [&cell.mismatch_id, &cell.consumer_id, &cell.provider_id] {
            if let EntryOutcome::Spawned { fiber_handle, .. } = outcome.entry(id).unwrap() {
                fiber_handle.dispose().await.unwrap();
            }
        }
        let js_zero = async {
            let mut zero = true;
            if let Some(executor) = &cell.consumer_js {
                zero &= close_v8(Arc::clone(executor)).await;
            }
            if let Some(executor) = &cell.provider_js {
                zero &= close_v8(Arc::clone(executor)).await;
            }
            zero
        }
        .await;
        let wasm_zero = cell
            .provider_wasm
            .iter()
            .chain(cell.consumer_wasm.iter())
            .all(|executor| executor.observer().resources() == WasmResourceSnapshot::default());
        let fiber_zero = [&cell.provider_id, &cell.consumer_id, &cell.mismatch_id]
            .iter()
            .all(|id| match outcome.entry(id).unwrap() {
                EntryOutcome::Spawned { fiber_handle, .. } => {
                    fiber_handle.state() == FiberState::Disposed
                }
                EntryOutcome::Failed { .. } => true,
                _ => false,
            });
        assert_semantic_set(
            cell.provider,
            cell.consumer,
            &evidence,
            fiber_zero && js_zero && wasm_zero,
        );
        t100_cells.push(serde_json::json!({
            "provider": format!("{:?}", cell.provider).to_ascii_lowercase(),
            "consumer": format!("{:?}", cell.consumer).to_ascii_lowercase(),
            "contract": {
                "namespace": "cordis.test",
                "package": "generated",
                "interface": "echo",
                "version": "1.0.0",
                "schemaSha256": "3857e2358d9a8b771cf95b483f10d3f9cecc8a03e09e5d4d0546cca36c5ebc52"
            },
            "mismatch": {
                "stage": "contract-lookup",
                "kind": evidence.mismatch_kind,
                "terminal": if cell.consumer == Language::Rust { "failed-apply" } else { "active-diagnostic" }
            },
            "stale": {
                "stage": "retained-reference-invoke",
                "kind": evidence.stale_kind,
                "replacementOccurrenceDistinct": evidence.initial_occurrence != evidence.replacement_occurrence,
                "replacementResponse": {"text": evidence.replacement_text, "bytes": evidence.replacement_bytes}
            },
            "terminal": {
                "fibers": if fiber_zero { "zero" } else { "nonzero" },
                "adapter": if js_zero && wasm_zero { "zero" } else { "nonzero" }
            }
        }));
    }
    println!(
        "T100_RECEIPT={}",
        serde_json::json!({
            "ticket": "T100",
            "authority": "core-service-store",
            "cells": t100_cells,
            "core": {"services": "zero", "fibers": "root-only"}
        })
    );
}
