//! Differential fixture execution within an existing V8 domain.

use super::*;

pub(super) fn function_plugin_evaluation(
    isolate: &mut JsRuntime,
    trace: Value,
) -> crate::v8_host::FixtureEvaluation {
    let state = isolate.op_state();
    let state = state.borrow();
    let domain = state.borrow::<crate::v8_host::DomainState>();
    crate::v8_host::FixtureEvaluation {
        trace,
        counters: domain.counters(),
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len(),
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    }
}

pub(super) async fn evaluate_component_plugin(
    isolate: &mut JsRuntime,
    instance: u64,
    shape: V8ComponentShape,
    fail: bool,
    context_proxy: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture_name = if context_proxy {
        "context-proxy.mjs"
    } else {
        "component-shapes.mjs"
    };
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios")
        .join(fixture_name);
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("component shapes fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-component-plugin-activate-{instance}.mjs"
    ))?;
    let shape = shape.fixture_key();
    let configs = if fail {
        "failureConfigs"
    } else {
        "successConfigs"
    };
    let source = format!(
        r#"import {{ components, successConfigs, failureConfigs, takeCheckpoint }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const shape = {};
const component = components[shape];
const context = ops.op_host_context_factory()(foreign);
const GeneratorFunction = function* () {{}}.constructor;
const AsyncGeneratorFunction = async function* () {{}}.constructor;
function isConstructor(callback) {{
  if (!callback.prototype) return false;
  if (callback instanceof GeneratorFunction) return false;
  if (AsyncGeneratorFunction !== Function && callback instanceof AsyncGeneratorFunction) return false;
  return true;
}}
try {{
  let callback;
  try {{
    if (typeof component === 'function') callback = component;
    else if (component && typeof component === 'object' && typeof component.apply === 'function') callback = component.apply;
  }} catch {{}}
  if (!callback) throw new Error('invalid component, expect function or object with an "apply" method, received ' + typeof component);
  let effect;
  if (isConstructor(callback)) {{
    const value = new callback(context, {configs}[shape]);
    for (const hook of value?.[Symbol.for('cordis.initHooks')] ?? []) hook();
    effect = value?.[Symbol.for('cordis.init')]?.();
  }} else {{
    effect = callback(context, {configs}[shape]);
  }}
  effect = await effect;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError('component Plugin effect already exists');
  }}
  ops.op_record_trace(takeCheckpoint(shape));
}} catch (error) {{
  const trace = takeCheckpoint(shape);
  if (trace !== undefined) ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(shape)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_component_plugin_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
    shape: V8ComponentShape,
    context_proxy: bool,
) -> anyhow::Result<Option<crate::v8_host::FixtureEvaluation>> {
    let fixture_name = if context_proxy {
        "context-proxy.mjs"
    } else {
        "component-shapes.mjs"
    };
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios")
        .join(fixture_name);
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("component shapes fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-component-plugin-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ takeCheckpoint }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const shape = {};
if (ops.op_function_plugin_effect_has(foreign)) {{
  const effect = ops.op_function_plugin_effect_take(foreign);
  await Reflect.apply(effect, undefined, []);
  ops.op_record_trace(takeCheckpoint(shape));
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(shape.fixture_key())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load component Plugin dispose module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run component Plugin dispose task")?;
    evaluated
        .await
        .context("evaluate component Plugin dispose task")?;
    let Some(trace) = take_recorded_trace(isolate) else {
        return Ok(None);
    };
    Ok(Some(function_plugin_evaluation(isolate, trace)))
}

pub(super) async fn evaluate_error_shapes(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/error-shapes.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("Error shape fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-error-shapes-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ run }} from {};
const context = globalThis.__cordisOps.op_host_context_factory()(BigInt({}));
globalThis.__cordisOps.op_record_trace(await run(context));
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "error-shapes").await
}

pub(super) async fn evaluate_source_map_diagnostics(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/source-map-diagnostics.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("source-map diagnostic fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-source-map-diagnostics-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ run }} from {};
const ops = globalThis.__cordisOps;
ops.op_record_trace(await run((label, error) => ops.op_host_exception_observe(label, error)));
"#,
        serde_json::to_string(fixture.as_str())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "source-map-diagnostics").await
}

pub(super) async fn evaluate_service_object_identity(
    isolate: &mut JsRuntime,
    instance: u64,
    consumer: bool,
    fail: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    evaluate_service_fixture(
        isolate,
        instance,
        consumer,
        fail,
        "service-object-identity",
        "Service identity",
        false,
    )
    .await
}

pub(super) async fn evaluate_mixin_configured_inject(
    isolate: &mut JsRuntime,
    instance: u64,
    role: V8MixinInjectRole,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/mixin-configured-inject.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("mixin configured inject fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-mixin-configured-inject-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ mixinPlugin, manualMixinPlugin, partialConflictMixinPlugin, provider, optionalProvider, consumer, arrayConsumer, takeCheckpoint }} from {};
import {{ Inject }} from 'cordis';
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const components = {{ mixinPlugin, manualMixinPlugin, partialConflictMixinPlugin, provider, optionalProvider, consumer, arrayConsumer }};
const component = components[{}];
const context = ops.op_host_context_factory()(foreign, Inject.resolve(component.inject));
try {{
  let effect = component(context, {});
  effect = await effect;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError('Mixin configured inject Plugin effect already exists');
  }}
  ops.op_record_trace(takeCheckpoint());
}} catch (error) {{
  const trace = takeCheckpoint();
  if (trace !== undefined) ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(role.fixture_key())?,
        if matches!(role, V8MixinInjectRole::FailingMixin) {
            "{ fail: true }"
        } else {
            "{}"
        },
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_mixin_configured_inject_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<Option<crate::v8_host::FixtureEvaluation>> {
    evaluate_service_fixture_disposal(
        isolate,
        instance,
        "mixin-configured-inject",
        "Mixin configured inject",
    )
    .await
}

pub(super) async fn evaluate_service_object_identity_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<Option<crate::v8_host::FixtureEvaluation>> {
    evaluate_service_fixture_disposal(
        isolate,
        instance,
        "service-object-identity",
        "Service identity",
    )
    .await
}

pub(super) async fn evaluate_service_value_shapes(
    isolate: &mut JsRuntime,
    instance: u64,
    consumer: bool,
    fail: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    evaluate_service_fixture(
        isolate,
        instance,
        consumer,
        fail,
        "service-value-shapes",
        "Service value shapes",
        false,
    )
    .await
}

pub(super) async fn evaluate_service_fixture(
    isolate: &mut JsRuntime,
    instance: u64,
    consumer: bool,
    fail: bool,
    fixture_name: &str,
    diagnostic_name: &str,
    portable_facade: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("fixtures/scenarios/{fixture_name}.mjs"));
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("{diagnostic_name} fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-{fixture_name}-activate-{instance}.mjs"
    ))?;
    let role = if consumer { "consumer" } else { "provider" };
    let (facade_import, facade_call) = if portable_facade {
        let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/portable/generated-echo.mjs");
        let binding = ModuleSpecifier::from_file_path(binding)
            .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
        (
            format!(
                "import {{ provideEchoFromLocal }} from {};",
                serde_json::to_string(binding.as_str())?
            ),
            "provideEchoFromLocal(context, provider.provide[0]);",
        )
    } else {
        (String::new(), "")
    };
    let source = format!(
        r#"import {{ provider, consumer, takeCheckpoint }} from {};
{facade_import}
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const component = {} === 'consumer' ? consumer : provider;
const context = ops.op_host_context_factory()(foreign);
try {{
  let effect = component(context, {{ fail: {} }});
  effect = await effect;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError({} + ' Plugin effect already exists');
  }}
  {facade_call}
  ops.op_record_trace(takeCheckpoint());
}} catch (error) {{
  const trace = takeCheckpoint();
  if (trace !== undefined) ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(role)?,
        serde_json::to_string(&fail)?,
        serde_json::to_string(diagnostic_name)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_service_value_shapes_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<Option<crate::v8_host::FixtureEvaluation>> {
    evaluate_service_fixture_disposal(
        isolate,
        instance,
        "service-value-shapes",
        "Service value shapes",
    )
    .await
}

pub(super) async fn evaluate_service_fixture_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
    fixture_name: &str,
    diagnostic_name: &str,
) -> anyhow::Result<Option<crate::v8_host::FixtureEvaluation>> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("fixtures/scenarios/{fixture_name}.mjs"));
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("{diagnostic_name} fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-{fixture_name}-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ takeCheckpoint }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
if (ops.op_function_plugin_effect_has(foreign)) {{
  const effect = ops.op_function_plugin_effect_take(foreign);
  await Reflect.apply(effect, undefined, []);
  ops.op_record_trace(takeCheckpoint());
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .with_context(|| format!("load {diagnostic_name} dispose module"))?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .with_context(|| format!("run {diagnostic_name} dispose task"))?;
    evaluated
        .await
        .with_context(|| format!("evaluate {diagnostic_name} dispose task"))?;
    let Some(trace) = take_recorded_trace(isolate) else {
        return Ok(None);
    };
    Ok(Some(function_plugin_evaluation(isolate, trace)))
}

pub(super) async fn evaluate_config_standard_schema(
    isolate: &mut JsRuntime,
    instance: u64,
    shape: V8ComponentShape,
    prepared: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/config-standard-schema.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("config Standard Schema fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-config-standard-schema-activate-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ components, takeTrace, describeError }} from {};
import {{ ValidationError }} from 'cordis';
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const shape = {};
const component = components[shape];
const config = ops.op_prepared_config_get(BigInt({}));
const context = ops.op_host_context_factory()(foreign);
const GeneratorFunction = function* () {{}}.constructor;
const AsyncGeneratorFunction = async function* () {{}}.constructor;
function isConstructor(callback) {{
  if (!callback.prototype) return false;
  if (callback instanceof GeneratorFunction) return false;
  if (AsyncGeneratorFunction !== Function && callback instanceof AsyncGeneratorFunction) return false;
  return true;
}}
try {{
  let callback;
  try {{
    if (typeof component === 'function') callback = component;
    else if (component && typeof component === 'object' && typeof component.apply === 'function') callback = component.apply;
  }} catch {{}}
  if (!callback) throw new Error('invalid component, expect function or object with an "apply" method, received ' + typeof component);
  let effect;
  if (isConstructor(callback)) {{
    const value = new callback(context, config);
    for (const hook of value?.[Symbol.for('cordis.initHooks')] ?? []) hook();
    effect = value?.[Symbol.for('cordis.init')]?.();
  }} else {{
    effect = callback(context, config);
  }}
  effect = await effect;
  if (effect !== undefined && effect !== null && typeof effect !== 'function') {{
    throw new TypeError('Invalid effect');
  }}
  if (typeof effect === 'function' && !ops.op_function_plugin_effect_set(foreign, effect)) {{
    throw new TypeError('config Plugin effect already exists');
  }}
  ops.op_record_trace(takeTrace(shape));
}} catch (error) {{
  const trace = takeTrace(shape);
  trace.error = describeError(error, ValidationError);
  ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(shape.fixture_key())?,
        serde_json::to_string(&prepared.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_config_preparation(
    isolate: &mut JsRuntime,
    prepared: u64,
    operation: u64,
    definition: &V8GuestConfig,
) -> anyhow::Result<()> {
    let (shape, scenario) = match &definition.workload {
        V8Workload::ConfigStandardSchema { shape, scenario } => (*shape, *scenario),
        _ => anyhow::bail!("config preparation requires a config Standard Schema workload"),
    };
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/config-standard-schema.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("config Standard Schema fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-config-standard-schema-prepare-{prepared}-{operation}.mjs"
    ))?;
    let source = format!(
        r#"import {{ components, configs, takeTrace, describeError }} from {};
import {{ resolveConfig, ValidationError }} from 'cordis';
const ops = globalThis.__cordisOps;
const shape = {};
const scenario = {};
const component = components[shape];
const raw = scenario === 'default' ? undefined : configs[shape][scenario];
try {{
  const value = resolveConfig({{ Config: component.Config }}, raw);
  ops.op_prepared_config_set(BigInt({}), value);
}} catch (error) {{
  const trace = takeTrace(shape);
  trace.error = describeError(error, ValidationError);
  ops.op_record_trace(trace);
  throw error;
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(shape.fixture_key())?,
        serde_json::to_string(scenario.fixture_key())?,
        serde_json::to_string(&prepared.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load config Standard Schema preparation module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run config Standard Schema preparation task")?;
    evaluated
        .await
        .context("evaluate config Standard Schema preparation task")?;
    Ok(())
}

pub(super) async fn evaluate_config_standard_schema_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
    shape: V8ComponentShape,
) -> anyhow::Result<Option<crate::v8_host::FixtureEvaluation>> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/config-standard-schema.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("config Standard Schema fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-config-standard-schema-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ takeTrace }} from {};
const ops = globalThis.__cordisOps;
const foreign = BigInt({});
const shape = {};
if (ops.op_function_plugin_effect_has(foreign)) {{
  const effect = ops.op_function_plugin_effect_take(foreign);
  await Reflect.apply(effect, undefined, []);
  ops.op_record_trace(takeTrace(shape));
}}
"#,
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(shape.fixture_key())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load config Standard Schema dispose module")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run config Standard Schema dispose task")?;
    evaluated
        .await
        .context("evaluate config Standard Schema dispose task")?;
    let Some(trace) = take_recorded_trace(isolate) else {
        return Ok(None);
    };
    Ok(Some(function_plugin_evaluation(isolate, trace)))
}

pub(super) async fn evaluate_domain_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
    fail: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let expression = if fail {
        "fail()".to_owned()
    } else {
        format!("activate({}, singleton)", serde_json::to_string(label)?)
    };
    evaluate_domain_operation(isolate, instance, "activate", &expression).await
}

pub(super) async fn evaluate_virtual_cordis(
    isolate: &mut JsRuntime,
    instance: u64,
    fail: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/virtual-cordis.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("virtual cordis fixture path is not a file URL"))?;
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-virtual-cordis-{instance}.mjs"))?;
    let function = if fail { "runFailure" } else { "run" };
    let source = format!(
        "import {{ {function} }} from {};\nglobalThis.__cordisOps.op_record_trace(await {function}());\n",
        serde_json::to_string(fixture.as_str())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load virtual cordis entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run virtual cordis task")?;
    evaluated.await.context("evaluate virtual cordis task")?;

    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
    let trace = domain
        .trace
        .take()
        .context("virtual cordis fixture did not publish a trace")?;
    Ok(crate::v8_host::FixtureEvaluation {
        trace,
        counters: domain.counters(),
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len(),
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    })
}

pub(super) async fn evaluate_context_construction(
    isolate: &mut JsRuntime,
    instance: u64,
    fail: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/context-construction.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("Context construction fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-context-construction-{instance}.mjs"
    ))?;
    let function = if fail { "runFailure" } else { "run" };
    let source = format!(
        "import {{ {function} }} from {};\nglobalThis.__cordisOps.op_record_trace(await {function}());\n",
        serde_json::to_string(fixture.as_str())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load Context construction entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run Context construction task")?;
    evaluated
        .await
        .context("evaluate Context construction task")?;
    let trace = take_recorded_trace(isolate)
        .context("Context construction fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

pub(super) async fn evaluate_child_registry(
    isolate: &mut JsRuntime,
    instance: u64,
    fail: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/child-registry.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("child Registry fixture path is not a file URL"))?;
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-child-registry-{instance}.mjs"))?;
    let function = if fail { "runFailure" } else { "run" };
    let source = format!(
        "import {{ {function} }} from {};\nconst ops = globalThis.__cordisOps;\nconst context = ops.op_host_context_factory()(BigInt({}));\nops.op_record_trace(await {function}(context));\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load child Registry entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run child Registry task")?;
    evaluated.await.context("evaluate child Registry task")?;
    let trace =
        take_recorded_trace(isolate).context("child Registry fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

pub(super) async fn evaluate_child_update_replace(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/child-update-replace.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("child lifecycle fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-child-update-replace-{instance}.mjs"
    ))?;
    let source = format!(
        "import {{ run }} from {};\nconst ops = globalThis.__cordisOps;\nconst context = ops.op_host_context_factory()(BigInt({}));\nops.op_record_trace(await run(context));\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load child lifecycle entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run child lifecycle task")?;
    evaluated.await.context("evaluate child lifecycle task")?;
    let trace =
        take_recorded_trace(isolate).context("child lifecycle fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

pub(super) async fn evaluate_child_self_dispose(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/child-self-dispose.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("child self-dispose fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-child-self-dispose-{instance}.mjs"
    ))?;
    let source = format!(
        "import {{ run }} from {};\nconst ops = globalThis.__cordisOps;\nconst context = ops.op_host_context_factory()(BigInt({}));\nops.op_record_trace(await run(context));\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load child self-dispose entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run child self-dispose task")?;
    evaluated
        .await
        .context("evaluate child self-dispose task")?;
    let trace = take_recorded_trace(isolate)
        .context("child self-dispose fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

pub(super) async fn evaluate_child_lifecycle_cleanup(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/lifecycle-cleanup.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("lifecycle cleanup fixture path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-child-lifecycle-cleanup-{instance}.mjs"
    ))?;
    let source = format!(
        "import {{ run }} from {};\nconst ops = globalThis.__cordisOps;\nconst context = ops.op_host_context_factory()(BigInt({}));\nops.op_record_trace(await run(context));\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .context("load lifecycle cleanup entry")?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .context("run lifecycle cleanup task")?;
    evaluated.await.context("evaluate lifecycle cleanup task")?;
    let trace = take_recorded_trace(isolate)
        .context("lifecycle cleanup fixture did not publish a trace")?;
    Ok(function_plugin_evaluation(isolate, trace))
}

pub(super) async fn evaluate_domain_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let expression = format!("dispose({})", serde_json::to_string(label)?);
    evaluate_domain_operation(isolate, instance, "dispose", &expression).await
}

pub(super) async fn evaluate_domain_operation(
    isolate: &mut JsRuntime,
    instance: u64,
    phase: &str,
    expression: &str,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/scenarios/domain-lease.mjs");
    let fixture = ModuleSpecifier::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("domain lease fixture path is not a file URL"))?;
    let singleton =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/modules/singleton.mjs");
    let singleton = ModuleSpecifier::from_file_path(singleton)
        .map_err(|_| anyhow::anyhow!("singleton fixture path is not a file URL"))?;
    let specifier =
        ModuleSpecifier::parse(&format!("file:///cordis-v8-domain-{phase}-{instance}.mjs"))?;
    let source = format!(
        "import {{ activate, dispose, fail }} from {};\nimport {{ singleton }} from {};\nglobalThis.__cordisOps.op_record_trace({expression});\n",
        serde_json::to_string(fixture.as_str())?,
        serde_json::to_string(singleton.as_str())?,
    );
    let module = isolate
        .load_side_es_module_from_code(&specifier, source)
        .await
        .with_context(|| format!("load shared domain {phase} module"))?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .with_context(|| format!("run shared domain {phase} task"))?;
    evaluated
        .await
        .with_context(|| format!("evaluate shared domain {phase} task"))?;

    let state = isolate.op_state();
    let mut state = state.borrow_mut();
    let domain = state.borrow_mut::<crate::v8_host::DomainState>();
    let trace = domain
        .trace
        .take()
        .with_context(|| format!("shared domain {phase} did not publish a trace"))?;
    Ok(crate::v8_host::FixtureEvaluation {
        trace,
        counters: domain.counters(),
        live_dispatch_sessions: domain.dispatch_sessions.len(),
        live_event_callbacks: domain.event_callbacks.len(),
        live_event_registrations: domain.event_callbacks.len(),
        live_next_tokens: domain.consumed_next_tokens.len(),
        terminal_ledger: Default::default(),
        module_evaluation_us: 0,
        runtime_create_us: Vec::new(),
        bridge_ns: Vec::new(),
        cleanup_us: Vec::new(),
    })
}
