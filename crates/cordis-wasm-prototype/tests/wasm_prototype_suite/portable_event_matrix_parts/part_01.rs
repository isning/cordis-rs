use crate::harness::{self, cordis_test};
const _: u64 = harness::DEFAULT_WATCHDOG_TIMEOUT_MS;
use crate::support;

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
    PreparedTargetCatalogBuilder, PreparedTargetIdentity, Sha256Digest,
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
fn start_v8(id: V8CompatibilityDomainId) -> Arc<V8ActorExecutor> {
    Arc::new(V8ActorExecutor::start_compatibility_domain(id, Default::default()).unwrap())
}

include!("../../../../cordis-executor/fixtures/portable/generated_lookup.rs");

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

const COMPONENT: &[u8] = include_bytes!("../../fixtures/rust-guest.component.wasm");
use crate::component_import_graph;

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
                let executor =
                    V8ActorExecutor::start_compatibility_domain(domain.clone(), Default::default())
                        .unwrap();
                Self::JavaScript(Arc::new(executor), domain)
            }
            Language::Wasm => Self::Wasm(wasm.clone()),
        }
    }

    pub(crate) fn add<P, J>(
        &self,
        (catalog, plan): (&mut PreparedTargetCatalogBuilder, &mut LoadPlanBuilder),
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
                let binding = include_bytes!("../../../../cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs");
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
        PreparedTargetIdentity::new(
            key,
            "cordis-event-fixture",
            Some("1.0.0"),
            Sha256Digest::of(artifact),
            entrypoint,
            module,
            executor,
            "cordis-portable-event@1",
            "generated-portable",
            "trusted-host",
        )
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
