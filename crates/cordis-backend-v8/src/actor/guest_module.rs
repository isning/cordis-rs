//! Shared V8 module evaluation and one-shot guest operation boundaries.

use std::{future::Future, task::Poll};

use anyhow::Context as _;
use deno_core::{JsRuntime, ModuleSpecifier};
use serde_json::Value;

use super::fixture_eval::function_plugin_evaluation;
use crate::v8_host::{FixtureEvaluation, take_correlated_trace, take_recorded_trace};

pub(super) async fn evaluate_loaded_module(
    isolate: &mut JsRuntime,
    module: deno_core::ModuleId,
    phase: &str,
) -> anyhow::Result<()> {
    let mut evaluated = std::pin::pin!(isolate.mod_evaluate(module));
    futures::future::poll_fn(|cx| {
        let event_loop = isolate.poll_event_loop(cx, Default::default());
        if let Poll::Ready(Err(error)) = event_loop {
            return Poll::Ready(Err(anyhow::Error::new(error)));
        }
        if let Poll::Ready(result) = evaluated.as_mut().poll(cx) {
            return Poll::Ready(result.map_err(anyhow::Error::new));
        }
        match event_loop {
            Poll::Ready(Ok(())) => Poll::Ready(Err(anyhow::anyhow!(
                "module promise remained pending after event-loop quiescence"
            ))),
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => unreachable!("handled above"),
        }
    })
    .await
    .with_context(|| format!("evaluate {phase} task"))?;
    Ok(())
}

pub(super) async fn evaluate_service_json(
    isolate: &mut JsRuntime,
    instance: u64,
    turn: u64,
    service: &str,
    method: &str,
    args: &[Value],
) -> anyhow::Result<Value> {
    let specifier = ModuleSpecifier::parse(&format!("file:///cordis-v8-service-call-{turn}.mjs"))?;
    let source = format!(
        r#"import {{ ops }} from 'cordis:internal-bridge';
const ctx = ops.op_host_context_factory()(BigInt({instance}));
const target = ctx.get({}, false);
const callback = target?.[{}];
if (typeof callback !== 'function') throw new TypeError('Service method is not callable');
const result = await callback.apply(target, {});
ops.op_record_correlated_trace(BigInt({instance}), result ?? null);
"#,
        serde_json::to_string(service)?,
        serde_json::to_string(method)?,
        serde_json::to_string(args)?,
    );
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source).await?;
    let result = evaluate_loaded_module(isolate, module, "service-call").await;
    let trace = take_correlated_trace(isolate, instance);
    result?;
    trace.context("service call did not publish its result")
}

pub(super) async fn evaluate_function_plugin_operation(
    isolate: &mut JsRuntime,
    specifier: ModuleSpecifier,
    source: String,
    phase: &str,
) -> anyhow::Result<FixtureEvaluation> {
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
        .await
        .with_context(|| format!("load function Plugin {phase} module"))?;
    let evaluated = isolate.mod_evaluate(module);
    isolate
        .run_event_loop(Default::default())
        .await
        .with_context(|| format!("run function Plugin {phase} task"))?;
    evaluated
        .await
        .with_context(|| format!("evaluate function Plugin {phase} task"))?;
    let trace = take_recorded_trace(isolate)
        .with_context(|| format!("function Plugin {phase} did not publish a trace"))?;
    Ok(function_plugin_evaluation(isolate, trace))
}

pub(super) async fn evaluate_package_operation_until_settled(
    isolate: &mut JsRuntime,
    specifier: ModuleSpecifier,
    source: String,
    phase: &str,
) -> anyhow::Result<FixtureEvaluation> {
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
        .await
        .with_context(|| format!("load {phase} module"))?;
    let result = evaluate_loaded_module(isolate, module, phase).await;
    let trace = take_recorded_trace(isolate);
    result?;
    let trace = trace.with_context(|| format!("{phase} did not publish a trace"))?;
    Ok(function_plugin_evaluation(isolate, trace))
}
