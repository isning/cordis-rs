//! One Loader graph drives all nine real portable Event query and Around adapter cells.

#[path = "support/mod.rs"]
mod support;

use cordis_core::event::{
    DispatchError, ListenerOptions, ListenerRegistration, ListenerRegistrationId,
    PortableEventFailure, PortableNextError, QueryOutcome,
};
use cordis_core::service::{PortableContract, PortableValueNode, ValuePacket};
use cordis_core::{Context, FiberHandle, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignPlugin, NativePortableCodecError, NativePortableEvent,
    NativePortableEventContextExt, NativePortableEventError, NativePortableNext,
};
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
};
use cordis_loader::outcome::{EntryOutcome, LoadOutcome};
use cordis_loader::package_catalog::{
    PreparedTargetCatalogBuilder, PreparedTargetIdentity, PreparedTargetSpec, Sha256Digest,
    TargetFailure, TargetPhase,
};
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_wasm_prototype::{
    BASE_WORLD, VALUE_PACKET_SCHEMA, ValueNode as WasmValueNode, ValuePacket as WasmValuePacket,
    WASMTIME_VERSION, WasmExecutor, WasmOutputService, WasmPluginConfig, WasmResourceSnapshot,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

include!("../../cordis-executor/fixtures/portable/generated_lookup.rs");

pub(crate) async fn verify_event_store_drained(root: &Context) {
    assert_eq!(
        Lookup::query(root, "observe-error".into()).await.unwrap(),
        QueryOutcome::Miss
    );
    assert_eq!(
        Lookup::waterfall(root, "unhandled".into(), |value| async move { Ok(value) })
            .await
            .unwrap(),
        "unhandled"
    );
}

const COMPONENT: &[u8] = include_bytes!("fixtures/rust-guest.component.wasm");
#[path = "support/component_import_graph.rs"]
mod component_import_graph;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Language {
    Rust,
    JavaScript,
    Wasm,
}
impl Language {
    pub(crate) const ALL: [Self; 3] = [Self::Rust, Self::JavaScript, Self::Wasm];
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::JavaScript => "javascript",
            Self::Wasm => "wasm",
        }
    }
}

fn expected(provider: Language, consumer: Language) -> String {
    let input = match consumer {
        Language::Rust => "rust",
        Language::JavaScript => "v8",
        Language::Wasm => "from-wasm-event",
    };
    match provider {
        Language::Rust => format!("native:{input}"),
        Language::JavaScript => format!("v8:{input}"),
        Language::Wasm => format!("{input}:wasm"),
    }
}
fn domain(provider: Language) -> (&'static str, &'static str, &'static str) {
    match provider {
        Language::Rust => (
            "domain-matrix-native",
            "lookup/matrix-native-refused",
            "native matrix responder refused the lookup",
        ),
        Language::JavaScript => (
            "domain-v8-provider",
            "lookup/v8-refused",
            "V8 responder refused the lookup",
        ),
        Language::Wasm => (
            "domain-wasm-provider",
            "lookup/wasm-refused",
            "Wasm responder refused the lookup",
        ),
    }
}

#[derive(Clone)]
struct MissProbe(Arc<AtomicUsize>);
impl Plugin for MissProbe {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        let calls = self.0.clone();
        let _r = Lookup::on_query(&ctx, ListenerOptions::default(), move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(None) }
        })?;
        Ok(())
    }
}
#[derive(Clone)]
struct TailProbe(Arc<AtomicUsize>);
impl Plugin for TailProbe {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        let calls = self.0.clone();
        let _r = Lookup::on_query(&ctx, ListenerOptions::default(), move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                Err(PortableEventFailure {
                    code: "matrix/unreachable-tail".into(),
                    message: "query continued after provider answer".into(),
                })
            }
        })?;
        Ok(())
    }
}
struct NativeProvider(Arc<Mutex<Option<ListenerRegistrationId>>>);
impl Plugin for NativeProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        let registration =
            Lookup::on_query(&ctx, ListenerOptions::default(), |value| async move {
                if matches!(
                    value.as_str(),
                    "domain-matrix-native" | "domain" | "domain-wasm"
                ) {
                    return Err(PortableEventFailure {
                        code: "lookup/matrix-native-refused".into(),
                        message: "native matrix responder refused the lookup".into(),
                    });
                }
                Ok(Some(format!("native:{value}")))
            })?;
        self.0.lock().replace(registration.correlation_id());
        Ok(())
    }
}
pub(crate) struct NativeConsumer(pub(crate) Arc<Mutex<Option<String>>>);
impl Plugin for NativeConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        let QueryOutcome::Answer(v) = Lookup::query(&ctx, "rust".into()).await? else {
            panic!("unanswered")
        };
        self.0.lock().replace(v);
        Ok(())
    }
}

pub(crate) struct NativeWaterfallConsumer(pub(crate) Arc<Mutex<Option<String>>>);
impl Plugin for NativeWaterfallConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        let value = Lookup::waterfall(&ctx, "rust".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("rust-tail:{value}"))
        })
        .await?;
        self.0.lock().replace(value);
        Ok(())
    }
}

struct NativeNextAlreadyUsedConsumer(Arc<Mutex<Option<String>>>);
impl Plugin for NativeNextAlreadyUsedConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        let value = Lookup::waterfall(&ctx, "double-next".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("rust-tail:{value}"))
        })
        .await?;
        self.0.lock().replace(value);
        Ok(())
    }
}

struct NativeWaterfallFailureConsumer(Arc<Mutex<Option<AdapterFailure>>>);
impl Plugin for NativeWaterfallFailureConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let error = Lookup::waterfall(&ctx, "matrix-failure".into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("rust-tail:{value}"))
        })
        .await
        .unwrap_err();
        let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
            panic!("native Around failure identity lost")
        };
        let portable = failure.portable_failure().unwrap();
        self.0.lock().replace(AdapterFailure {
            kind: format!("{:?}", failure.kind()),
            diagnostic: failure.diagnostic().to_owned(),
            code: portable.code.clone(),
            message: portable.message.clone(),
            receipt: failure
                .registration_id()
                .cloned()
                .expect("native Around occurrence receipt"),
        });
        Ok(())
    }
}

#[derive(Clone)]
struct StructuredAroundFailure {
    kind: String,
    diagnostic: String,
    code: Option<String>,
    message: Option<String>,
    receipt: ListenerRegistrationId,
}

struct NativeStructuredFailureConsumer {
    input: &'static str,
    output: Arc<Mutex<Option<StructuredAroundFailure>>>,
}
impl Plugin for NativeStructuredFailureConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let error = Lookup::waterfall(&ctx, self.input.into(), |value| async move {
            Ok::<_, PortableEventFailure>(format!("rust-tail:{value}"))
        })
        .await
        .unwrap_err();
        let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
            panic!("native Around structured failure identity lost")
        };
        let portable = failure.portable_failure();
        self.output.lock().replace(StructuredAroundFailure {
            kind: format!("{:?}", failure.kind()),
            diagnostic: failure.diagnostic().to_owned(),
            code: portable.map(|value| value.code.clone()),
            message: portable.map(|value| value.message.clone()),
            receipt: failure
                .registration_id()
                .cloned()
                .expect("listener receipt"),
        });
        Ok(())
    }
}

#[derive(Default)]
struct NativeAroundState {
    identities: Vec<ListenerRegistrationId>,
    controls: Vec<ListenerRegistration>,
}

struct NativeAround(Arc<Mutex<NativeAroundState>>);
impl Plugin for NativeAround {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        let registration =
            Lookup::on_around(&ctx, ListenerOptions::default(), |value, next| async move {
                let input = value.clone();
                let value = next.call(format!("native-before:{value}")).await?;
                if input == "double-next" {
                    let error = next.call(input).await.expect_err("second Next must fail");
                    assert!(matches!(
                        error,
                        NativePortableEventError::Next(PortableNextError::AlreadyUsed)
                    ));
                    return Ok(format!("{value}:second=AlreadyUsed"));
                }
                if input == "matrix-failure" {
                    return Err(NativePortableEventError::Codec(NativePortableCodecError {
                        code: "matrix/around-native".into(),
                        message: "native Around provider refused after Next".into(),
                    }));
                }
                if input == "matrix-codec" {
                    return Ok("invalid-output".into());
                }
                if input == "matrix-panic" {
                    panic!("native Around provider panic");
                }
                Ok(format!("{value}:native-after"))
            })?;
        let identity = registration.correlation_id();
        let mut state = self.0.lock();
        state.identities.push(identity);
        state.controls.push(registration);
        Ok(())
    }
}
#[derive(Clone)]
struct AdapterFailure {
    kind: String,
    diagnostic: String,
    code: String,
    message: String,
    receipt: ListenerRegistrationId,
}
struct NativeFailureConsumer {
    input: &'static str,
    output: Arc<Mutex<Option<AdapterFailure>>>,
}
impl Plugin for NativeFailureConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let error = Lookup::query(&ctx, self.input.into()).await.unwrap_err();
        let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
            panic!("native failure identity lost")
        };
        let portable = failure.portable_failure().unwrap();
        self.output.lock().replace(AdapterFailure {
            kind: format!("{:?}", failure.kind()),
            diagnostic: failure.diagnostic().to_owned(),
            code: portable.code.clone(),
            message: portable.message.clone(),
            receipt: failure
                .registration_id()
                .cloned()
                .expect("native occurrence receipt"),
        });
        Ok(())
    }
}

fn wasm(executor: Arc<WasmExecutor>, id: &str, command: &str) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(id, executor);
    let input = plugin.prepare(wasm_config(command)).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

fn wasm_config(command: &str) -> WasmPluginConfig {
    WasmPluginConfig {
        bytes: Arc::from(COMPONENT),
        plugin_id: "cordis.fixture.rust".into(),
        world: BASE_WORLD.into(),
        value_schema: VALUE_PACKET_SCHEMA.into(),
        operations: support::fixture_operations("cordis.fixture.rust"),
        initial_config: WasmValuePacket {
            root: 0,
            nodes: vec![WasmValueNode::Text(command.into())],
            resources: vec![],
        },
        control: None,
    }
}
fn v8(executor: Arc<V8ActorExecutor>, id: &str, config: V8GuestConfig) -> PreparedPlugin {
    let plugin = ForeignPlugin::new(id, executor);
    let input = plugin.prepare(config).unwrap();
    PreparedPlugin::from_input(plugin, input)
}

pub(crate) type FiberCapture = Arc<Mutex<Option<FiberHandle>>>;

struct Capture<P> {
    plugin: P,
    fiber: FiberCapture,
}

impl<P: Plugin + Sync> Plugin for Capture<P>
where
    P::Input: Sync,
{
    type Config = P::Config;
    type Input = P::Input;
    type PrepareError = P::PrepareError;
    type ApplyError = P::ApplyError;

    fn prepare(&self, config: P::Config) -> Result<P::Input, P::PrepareError> {
        self.plugin.prepare(config)
    }

    fn name(&self) -> std::borrow::Cow<'_, str> {
        self.plugin.name()
    }

    fn runtime_domain_shutdown(&self) -> Option<cordis_core::RuntimeDomainShutdown> {
        self.plugin.runtime_domain_shutdown()
    }

    async fn apply(&self, ctx: Context, input: &P::Input) -> Result<(), P::ApplyError> {
        self.fiber
            .lock()
            .replace(cordis_core::__internal::foreign_context_fiber_handle(&ctx));
        self.plugin.apply(ctx, input).await
    }
}

pub(crate) fn capture<P: Plugin + Sync>(
    plugin: P,
    config: P::Config,
    fiber: &FiberCapture,
) -> PreparedPlugin
where
    P::Input: Sync,
{
    let plugin = Capture {
        plugin,
        fiber: fiber.clone(),
    };
    let input = plugin
        .prepare(config)
        .unwrap_or_else(|error| panic!("Event fixture preparation: {error}"));
    PreparedPlugin::from_input(plugin, input)
}

#[derive(Clone)]
pub(crate) enum EventExecutor {
    Rust,
    JavaScript(Arc<V8ActorExecutor>, V8CompatibilityDomainId),
    Wasm(Arc<WasmExecutor>),
}

impl EventExecutor {
    fn foreign(&self) -> (Option<Arc<V8ActorExecutor>>, Option<Arc<WasmExecutor>>) {
        match self {
            Self::Rust => (None, None),
            Self::JavaScript(executor, _) => (Some(executor.clone()), None),
            Self::Wasm(executor) => (None, Some(executor.clone())),
        }
    }

    pub(crate) fn new(language: Language, key: &str, wasm: &Arc<WasmExecutor>) -> Self {
        match language {
            Language::Rust => Self::Rust,
            Language::JavaScript => {
                let domain = V8CompatibilityDomainId::new(key).unwrap();
                let executor = V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap();
                Self::JavaScript(Arc::new(executor), domain)
            }
            Language::Wasm => Self::Wasm(wasm.clone()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add<P, J>(
        &self,
        catalog: &mut PreparedTargetCatalogBuilder,
        plan: &mut LoadPlanBuilder,
        parent: &cordis_loader::EntryId,
        key: &str,
        native: P,
        javascript: J,
        command: &'static str,
    ) -> (cordis_loader::EntryId, FiberCapture)
    where
        P: Fn(&FiberCapture) -> PreparedPlugin + Send + Sync + 'static,
        J: Fn(V8CompatibilityDomainId) -> V8GuestConfig + Send + Sync + 'static,
    {
        let executor = self.clone();
        let key = key.to_owned();
        let fiber = FiberCapture::default();
        let captured = fiber.clone();
        let expected = json!({"key": key, "command": command});
        let entry_id = add_event_entry(
            catalog,
            plan,
            Some(parent),
            self.identity(&key),
            expected,
            move || match &executor {
                Self::Rust => native(&captured),
                Self::JavaScript(executor, domain) => capture(
                    ForeignPlugin::new(&key, executor.clone()),
                    javascript(domain.clone()),
                    &captured,
                ),
                Self::Wasm(executor) => capture(
                    ForeignPlugin::new(&key, executor.clone()),
                    wasm_config(command),
                    &captured,
                ),
            },
        );
        (entry_id, fiber)
    }

    fn identity(&self, key: &str) -> PreparedTargetIdentity {
        let (artifact, entrypoint, module, executor) = match self {
            Self::Rust => return identity(key),
            Self::JavaScript(..) => {
                let binding = include_bytes!(
                    "../../cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs"
                );
                (
                    binding.as_slice(),
                    "generated-lookup.mjs",
                    Sha256Digest::of(binding.as_slice()),
                    "v8",
                )
            }
            Self::Wasm(_) => (
                COMPONENT,
                "rust-guest.component.wasm",
                component_import_graph::digest(),
                "wasmtime",
            ),
        };
        PreparedTargetIdentity::new(PreparedTargetSpec {
            resolve_key: key,
            package_name: "cordis-event-fixture",
            package_version: Some("1.0.0"),
            artifact_sha256: Sha256Digest::of(artifact),
            entrypoint,
            module_graph_sha256: Some(module),
            executor_id: executor,
            executor_abi: "cordis-portable-event@1",
            semantic_profile: "generated-portable",
            environment_profile: "trusted-host",
        })
        .unwrap()
    }
}

pub(crate) fn add_event_entry(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
    parent: Option<&cordis_loader::EntryId>,
    identity: PreparedTargetIdentity,
    config: Value,
    prepare: impl Fn() -> PreparedPlugin + Send + Sync + 'static,
) -> cordis_loader::EntryId {
    let mut entry = PluginEntry::new(config.clone());
    entry.key = Some(identity.resolve_key().into());
    catalog
        .add_ready(identity, move |request: PluginRequest<'_>| {
            validate(request, &config)?;
            Ok(prepare())
        })
        .unwrap();
    plan.add_plugin(parent, entry).unwrap()
}

fn v8_receipt_id(error: &Value) -> u32 {
    error["receipt"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or_else(|| panic!("invalid V8 occurrence receipt: {}", error["receipt"]))
}

struct CellReceipt {
    provider: Language,
    consumer: Language,
    success: String,
    provider_id: ListenerRegistrationId,
    failure_id: ListenerRegistrationId,
    failure_kind: String,
    failure_code: String,
    miss_calls: usize,
    tail_calls: usize,
    provider_disposed: bool,
    consumer_disposed: bool,
    zero: bool,
}
fn add_query_probe<P>(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
    parent: &cordis_loader::EntryId,
    key: &str,
    probe: P,
) -> (cordis_loader::EntryId, FiberCapture)
where
    P: Plugin<Config = (), Input = ()> + Clone + Sync,
{
    let fiber = FiberCapture::default();
    let captured = fiber.clone();
    let id = add_event_entry(
        catalog,
        plan,
        Some(parent),
        identity(key),
        json!({"key": key}),
        move || capture(probe.clone(), (), &captured),
    );
    (id, fiber)
}

#[derive(Clone)]
struct Cell {
    provider: Language,
    consumer: Language,
    receipt: Arc<Mutex<Option<CellReceipt>>>,
    miss: FiberCapture,
    tail: FiberCapture,
    miss_calls: Arc<AtomicUsize>,
    tail_calls: Arc<AtomicUsize>,
    provider_fiber: FiberCapture,
    consumer_fiber: FiberCapture,
    provider_executor: EventExecutor,
    consumer_executor: EventExecutor,
    native_provider_identity: Arc<Mutex<Option<ListenerRegistrationId>>>,
    native: Arc<Mutex<Option<String>>>,
}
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
                let executor =
                    Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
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
    let art = include_bytes!("../../cordis-executor/fixtures/portable/generated_lookup.rs");
    let executor_id = format!("rust-v8-wasmtime@{WASMTIME_VERSION}");
    PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: key,
        package_name: "cordis-event-matrix",
        package_version: Some("1.0.0"),
        artifact_sha256: Sha256Digest::of(art),
        entrypoint: "generated_lookup.rs",
        module_graph_sha256: Some(component_import_graph::digest()),
        executor_id: &executor_id,
        executor_abi: "cordis-portable-event@1",
        semantic_profile: "generated-portable",
        environment_profile: "trusted-host",
    }).unwrap()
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    let js = Arc::new(V8ActorExecutor::start_compatibility_domain(reentry_domain.clone()).unwrap());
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
                catalog,
                plan,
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
                catalog,
                plan,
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
    let reentry_official: Value = serde_json::from_str(include_str!(
        "../../cordis-js-exact-prototype/artifacts/official-service-reentry.json"
    ))
    .unwrap();
    assert_eq!(
        reentry_official["cordis"]["commit"],
        "911b19dc13d7c48475ac015682be4d6677d31491"
    );
    assert_eq!(
        reentry_official["fixtureSha256"],
        Sha256Digest::of(JS_REENTRY_FIXTURE).to_hex()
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
                let executor =
                    Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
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
                let executor =
                    Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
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
            // registration reports StaleGeneration.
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
                    let executor = Arc::new(
                        V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap(),
                    );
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

const JS_IDENTITY_FIXTURE: &[u8] = include_bytes!(
    "../../cordis-js-exact-prototype/fixtures/scenarios/service-object-identity.mjs"
);

const JS_REENTRY_FIXTURE: &[u8] =
    include_bytes!("../../cordis-js-exact-prototype/fixtures/scenarios/service-reentry.mjs");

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
                PreparedTargetIdentity::new(PreparedTargetSpec {
                    resolve_key: &key,
                    package_name: "cordis-js-identity-fixture",
                    package_version: Some("1.0.0"),
                    artifact_sha256: Sha256Digest::of(source),
                    entrypoint: filename,
                    module_graph_sha256: Some(Sha256Digest::of(source)),
                    executor_id: "v8",
                    executor_abi: "cordis-exact-js",
                    semantic_profile: "executor-local",
                    environment_profile: "trusted-host",
                })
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    let js = Arc::new(V8ActorExecutor::start_compatibility_domain(domain.clone()).unwrap());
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
                catalog,
                plan,
                parent.as_ref().unwrap(),
                &format!("{key}/provider"),
                move |fiber| capture(NativeAround(native_state.clone()), (), fiber),
                V8GuestConfig::portable_event_restart_probe_listener,
                "portable-event-around-retained",
            );
            let (consumer_id, consumer_fiber) = consumer_executor.add(
                catalog,
                plan,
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
    let official: Value = serde_json::from_str(include_str!(
        "../../cordis-js-exact-prototype/artifacts/official-service-object-identity.json"
    ))
    .unwrap();
    assert_eq!(
        official["cordis"]["commit"],
        "911b19dc13d7c48475ac015682be4d6677d31491"
    );
    assert_eq!(
        official["fixtureSha256"],
        Sha256Digest::of(JS_IDENTITY_FIXTURE).to_hex()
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

#[allow(dead_code)]
mod reentry_facade {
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

    include!("../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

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
