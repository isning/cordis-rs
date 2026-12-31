use crate::harness::{self, cordis_test};
const _: u64 = harness::DEFAULT_WATCHDOG_TIMEOUT_MS;
use crate::support;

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
    Sha256Digest, TargetFailure, TargetPhase,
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
fn start_v8(id: V8CompatibilityDomainId) -> Arc<V8ActorExecutor> {
    Arc::new(V8ActorExecutor::start_compatibility_domain(id, Default::default()).unwrap())
}

const RUST_COMPONENT: &[u8] = include_bytes!("../../fixtures/rust-guest.component.wasm");
use crate::component_import_graph;

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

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
                        status: None,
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
    (key, package): (&str, &str),
    artifact: Sha256Digest,
    entrypoint: &str,
    graph: Sha256Digest,
    executor: &str,
    abi: &str,
    profile: &str,
) -> PreparedTargetIdentity {
    PreparedTargetIdentity::new(
            key,
            package,
            Some("1.0.0"),
            artifact,
            entrypoint,
            graph,
            executor,
            abi,
            profile,
            "trusted-host",
        )
    .unwrap()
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
