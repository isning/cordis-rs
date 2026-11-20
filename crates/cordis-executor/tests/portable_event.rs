//! Generated native portable Event adapter over Core's authoritative EventStore.

use cordis_core::event::{
    DispatchError, InvocationFailureKind, ListenerOptions, ListenerRegistration,
    PortableEventContract, PortableEventFailure, QueryOutcome,
};
use cordis_core::service::{PortableContract, PortableValueNode, ValuePacket};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, NativePortableCodecError,
    NativePortableEvent, NativePortableEventContextExt, NativePortableEventError,
    NativePortableNext, PluginExecutor, PortableWaterfallSuspensionError,
};
use parking_lot::{Condvar, Mutex};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::convert::Infallible;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct Captures(Mutex<Vec<ForeignContext>>);

struct Executor(Arc<Captures>);
impl PluginExecutor for Executor {
    type Config = ();
    type Definition = ();
    type Instance = Instance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<Instance, Infallible>> {
        let captures = self.0.clone();
        Box::pin(async move { Ok(Instance(captures)) })
    }
}

struct Instance(Arc<Captures>);
impl ForeignInstance for Instance {
    type Error = Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Infallible>> {
        self.0.0.lock().push(context);
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(async { Ok(()) })
    }
}

struct CancellationProbe(Arc<AtomicBool>);

impl Drop for CancellationProbe {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct BlockingCancellationProbe {
    entered: Arc<AtomicBool>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for BlockingCancellationProbe {
    fn drop(&mut self) {
        self.entered.store(true, Ordering::SeqCst);
        let (released, wake) = &*self.release;
        let mut released = released.lock();
        while !*released {
            wake.wait(&mut released);
        }
    }
}

include!("../fixtures/portable/generated_lookup.rs");

fn lookup_contract() -> PortableEventContract {
    PortableEventContract::new(
        Lookup::event_name(),
        Lookup::args_contract(),
        Lookup::output_contract(),
    )
    .unwrap()
}

#[test]
fn generated_contract_digests_match_the_canonical_event_schema() {
    let schema: Value =
        serde_json::from_str(include_str!("../fixtures/portable/lookup.event.json")).unwrap();
    let events = schema["events"].as_array().unwrap();
    let contract = |rust_type: &str, side: &str| {
        let event = events
            .iter()
            .find(|event| event["rustType"] == rust_type)
            .unwrap();
        let mut semantic = serde_json::json!({
            "schemaVersion": schema["schemaVersion"],
            "abi": schema["abi"],
            "contract": event[side],
        });
        semantic.sort_all_objects();
        let bytes = serde_json::to_vec(&semantic).unwrap();
        <[u8; 32]>::from(Sha256::digest(bytes))
    };

    assert_eq!(
        Lookup::args_contract().schema_sha256(),
        &contract("Lookup", "args")
    );
    assert_eq!(
        Lookup::output_contract().schema_sha256(),
        &contract("Lookup", "output")
    );
    assert_eq!(
        IncompatibleLookup::args_contract().schema_sha256(),
        &contract("IncompatibleLookup", "args")
    );

    let generated_js =
        include_str!("../../cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs");
    let js_digests = generated_js
        .match_indices("schemaSha256: Object.freeze([")
        .map(|(start, marker)| {
            let values = &generated_js[start + marker.len()..];
            let values = &values[..values.find(']').unwrap()];
            let bytes = values
                .split(',')
                .map(|value| value.trim().parse::<u8>().unwrap())
                .collect::<Vec<_>>();
            <[u8; 32]>::try_from(bytes).unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(js_digests[0], contract("Lookup", "args"));
    assert_eq!(js_digests[1], contract("Lookup", "output"));
    assert_eq!(js_digests[2], contract("IncompatibleLookup", "args"));
    assert_eq!(js_digests[3], contract("IncompatibleLookup", "output"));
    assert_eq!(js_digests.len(), 4);
}

struct NativeProvider;

impl Plugin for NativeProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Self::ApplyError> {
        let _listener =
            Lookup::on_query(&context, ListenerOptions::default(), |value| async move {
                Ok(Some(format!("native:{value}")))
            })?;
        Ok(())
    }
}

struct NativeConsumer(Arc<Mutex<Option<String>>>);

impl Plugin for NativeConsumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Self::ApplyError> {
        let QueryOutcome::Answer(output) = Lookup::query(&context, "plugin".to_string()).await?
        else {
            return Err(NativePortableEventError::StaleGeneration);
        };
        self.0.lock().replace(output);
        Ok(())
    }
}

#[tokio::test]
async fn ordinary_native_plugins_use_the_same_core_portable_event_seam() {
    let root = Context::new();
    let provider = root
        .spawn(PreparedPlugin::from_input(NativeProvider, ()))
        .await
        .unwrap();
    let output = Arc::new(Mutex::new(None));
    let consumer = root
        .spawn(PreparedPlugin::from_input(
            NativeConsumer(output.clone()),
            (),
        ))
        .await
        .unwrap();
    assert_eq!(output.lock().as_deref(), Some("native:plugin"));
    consumer.dispose().await.unwrap();
    provider.dispose().await.unwrap();
}

#[tokio::test]
async fn native_query_uses_core_listener_order_and_contract_preflight() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["first", "second", "caller"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let calls = Arc::new(AtomicUsize::new(0));

    let first_calls = calls.clone();
    let first = contexts[0]
        .on_native_query::<Lookup, _, _>(ListenerOptions::default(), move |value| {
            first_calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok((value == "answer").then(|| "first".to_string())) }
        })
        .unwrap();
    let mismatch_calls = calls.clone();
    let mismatch = contexts[1].on_native_query::<IncompatibleLookup, _, _>(
        ListenerOptions::default(),
        move |_| {
            mismatch_calls.fetch_add(100, Ordering::SeqCst);
            async move { Ok(None) }
        },
    );
    assert!(matches!(
        mismatch,
        Err(NativePortableEventError::Registration(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let second_calls = calls.clone();
    let second = contexts[1]
        .on_native_query::<Lookup, _, _>(ListenerOptions::default(), move |_| {
            second_calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok(Some("second".to_string())) }
        })
        .unwrap();

    assert_eq!(
        contexts[2]
            .query_native::<Lookup>("miss-first".to_string())
            .await
            .unwrap(),
        QueryOutcome::Answer("second".to_string())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        contexts[2]
            .query_native::<Lookup>("answer".to_string())
            .await
            .unwrap(),
        QueryOutcome::Answer("first".to_string())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    assert!(first.remove());
    assert_eq!(
        contexts[2]
            .query_native::<Lookup>("answer".to_string())
            .await
            .unwrap(),
        QueryOutcome::Answer("second".to_string())
    );
    assert!(second.remove());
    assert_eq!(
        contexts[2]
            .query_native::<Lookup>("answer".to_string())
            .await
            .unwrap(),
        QueryOutcome::Miss
    );

    fibers.pop().unwrap().dispose().await.unwrap();
    let calls_before_stale = calls.load(Ordering::SeqCst);
    assert!(matches!(
        contexts[2]
            .query_native::<Lookup>("answer".to_string())
            .await,
        Err(NativePortableEventError::StaleGeneration)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_stale);

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn native_consumer_rejects_schema_invalid_output_from_external_provider() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["external-provider", "native-consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let _external = contexts[0]
        .on_portable_query(
            lookup_contract(),
            Arc::new(|_| async {
                Ok(Some(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Text("invalid-output".into())],
                }))
            }),
            ListenerOptions::default(),
        )
        .unwrap();

    let error = contexts[1]
        .query_native::<Lookup>("request".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Codec(error) = error else {
        panic!("expected native decode to enforce the generated output schema");
    };
    assert_eq!(error.code, "lookup/invalid-output");
    assert_eq!(error.message, "output violates the generated schema");

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn native_around_uses_one_core_owned_single_use_next_capability() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["around", "caller"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let _around = Lookup::on_around(
        &contexts[0],
        ListenerOptions::default(),
        |value, next| async move {
            let duplicate = next.clone();
            let output = next.call(format!("{value}:around")).await?;
            assert!(matches!(
                duplicate.call("second-use".to_string()).await,
                Err(NativePortableEventError::Next(_))
            ));
            Ok(format!("{output}:return"))
        },
    )
    .unwrap();

    let output = Lookup::waterfall(&contexts[1], "start".to_string(), |value| async move {
        Ok(format!("{value}:tail"))
    })
    .await
    .unwrap();
    assert_eq!(output, "start:around:tail:return");

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn suspended_foreign_waterfall_resumes_the_transformed_guest_tail() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["around", "suspended-consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let _around = Lookup::on_around(
        &contexts[0],
        ListenerOptions::default(),
        |value, next| async move {
            let output = next.call(format!("{value}:around")).await?;
            Ok(format!("{output}:return"))
        },
    )
    .unwrap();

    let suspension = contexts[1]
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("start".into()).unwrap(),
        )
        .unwrap();
    let tail = suspension.suspend().await.unwrap();
    let tail_args = Lookup::decode_args(tail.args().clone()).unwrap();
    assert_eq!(tail_args, "start:around");
    let output = tail
        .resume(Ok(
            Lookup::encode_output(format!("{tail_args}:tail")).unwrap()
        ))
        .await
        .unwrap();
    assert_eq!(
        Lookup::decode_output(output).unwrap(),
        "start:around:tail:return"
    );

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn suspended_foreign_waterfall_is_generation_owned_and_cancelled_by_disposal() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["around", "suspended-consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let _around = Lookup::on_around(
        &contexts[0],
        ListenerOptions::default(),
        |value, next| async move { next.call(format!("{value}:around")).await },
    )
    .unwrap();

    let tail = contexts[1]
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("start".into()).unwrap(),
        )
        .unwrap()
        .suspend()
        .await
        .unwrap();

    fibers.pop().unwrap().dispose().await.unwrap();
    let error = tail
        .resume(Ok(Lookup::encode_output("must-not-run".into()).unwrap()))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        PortableWaterfallSuspensionError::StaleGeneration
    ));
    assert_eq!(root.runtime_snapshot().fibers().len(), 2);

    fibers.pop().unwrap().dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn suspended_foreign_waterfall_preserves_the_guest_tail_domain_error() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("suspended-consumer", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let context = captures.0.lock()[0].clone();

    let tail = context
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("start".into()).unwrap(),
        )
        .unwrap()
        .suspend()
        .await
        .unwrap();
    let error = tail
        .resume(Err(PortableEventFailure {
            code: "lookup/tail-refused".into(),
            message: "generated tail refusal".into(),
        }))
        .await
        .unwrap_err();
    let PortableWaterfallSuspensionError::Dispatch(DispatchError::Invocation(failure)) = error
    else {
        panic!("guest tail error lost its Core invocation classification");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.diagnostic().contains("lookup/tail-refused"));
    assert!(failure.diagnostic().contains("generated tail refusal"));

    fiber.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_suspend_cancels_and_joins_without_poisoning_the_generation() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["blocking-around", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let listener = Lookup::on_around(&contexts[0], ListenerOptions::default(), {
        let entered = entered.clone();
        let cancelled = cancelled.clone();
        move |_, _| {
            let entered = entered.clone();
            let guard = CancellationProbe(cancelled.clone());
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, NativePortableEventError>>().await
            }
        }
    })
    .unwrap();
    let suspension = contexts[1]
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("blocked".into()).unwrap(),
        )
        .unwrap();
    let caller = tokio::spawn(suspension.suspend());
    entered.notified().await;
    caller.abort();
    let _ = caller.await;
    while !cancelled.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }

    assert!(listener.remove());
    let healthy = contexts[1]
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("healthy".into()).unwrap(),
        )
        .unwrap()
        .suspend()
        .await
        .unwrap();
    let output = healthy
        .resume(Ok(Lookup::encode_output("healthy-tail".into()).unwrap()))
        .await
        .unwrap();
    assert_eq!(Lookup::decode_output(output).unwrap(), "healthy-tail");

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn stale_generation_refuses_suspension_before_starting_guest_work() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("consumer", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let observer = ForeignPlugin::new("event-observer", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&observer, ()).unwrap();
    let observer = root
        .spawn(PreparedPlugin::from_input(observer, input))
        .await
        .unwrap();
    let live = captures.0.lock()[1].clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let _listener = live
        .on_native_query::<Lookup, _, _>(ListenerOptions::default(), {
            let calls = calls.clone();
            move |value| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move { Ok(Some(value)) }
            }
        })
        .unwrap();
    live.query_native::<Lookup>("positive-control".into())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for boundary in ["restart", "dispose"] {
        let stale = captures.0.lock()[if boundary == "restart" { 0 } else { 2 }].clone();
        if boundary == "restart" {
            fiber.restart().await.unwrap();
        } else {
            fiber.dispose().await.unwrap();
        }

        let error = match stale.suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("must-not-start".into()).unwrap(),
        ) {
            Ok(_) => panic!("stale generation started a waterfall task"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            PortableWaterfallSuspensionError::StaleGeneration
        ));
        assert!(matches!(
            stale
                .query_portable(
                    lookup_contract(),
                    cordis_core::event::Routing::Unscoped,
                    Lookup::encode_args("must-not-dispatch".into()).unwrap(),
                )
                .await,
            Err(cordis_executor::PortableEventDispatchError::StaleGeneration)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            root.runtime_snapshot().fibers().len(),
            if boundary == "restart" { 3 } else { 2 }
        );
        println!("T111 boundary={boundary} event=stale-generation");
    }
    observer.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_joins_the_old_suspension_before_the_replacement_generation_runs() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["blocking-around", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let old = captures.0.lock()[1].clone();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let listener = Lookup::on_around(&captures.0.lock()[0], ListenerOptions::default(), {
        let entered = entered.clone();
        let cancelled = cancelled.clone();
        let release = release.clone();
        move |_, _| {
            let entered = entered.clone();
            let guard = BlockingCancellationProbe {
                entered: cancelled.clone(),
                release: release.clone(),
            };
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, NativePortableEventError>>().await
            }
        }
    })
    .unwrap();
    let suspended = old
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("old".into()).unwrap(),
        )
        .unwrap();
    let old_call = tokio::spawn(suspended.suspend());
    entered.notified().await;
    old_call.abort();
    let _ = old_call.await;
    while !cancelled.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    let restarting = {
        let fiber = fibers[1].clone();
        tokio::spawn(async move { fiber.restart().await })
    };
    tokio::task::yield_now().await;
    assert!(
        !restarting.is_finished(),
        "restart crossed the journal barrier before cancelled work joined"
    );
    {
        let (released, wake) = &*release;
        *released.lock() = true;
        wake.notify_all();
    }
    restarting.await.unwrap().unwrap();
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(listener.remove());

    let replacement = captures.0.lock().last().unwrap().clone();
    let tail = replacement
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("new".into()).unwrap(),
        )
        .unwrap()
        .suspend()
        .await
        .unwrap();
    let output = tail
        .resume(Ok(Lookup::encode_output("new-tail".into()).unwrap()))
        .await
        .unwrap();
    assert_eq!(Lookup::decode_output(output).unwrap(), "new-tail");

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_joins_caller_cancelled_suspension_before_crossing_terminal_barrier() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["blocking-around", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }

    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let listener = Lookup::on_around(&captures.0.lock()[0], ListenerOptions::default(), {
        let entered = entered.clone();
        let cancelled = cancelled.clone();
        let release = release.clone();
        move |_, _| {
            let entered = entered.clone();
            let guard = BlockingCancellationProbe {
                entered: cancelled.clone(),
                release: release.clone(),
            };
            async move {
                entered.notify_one();
                let _guard = guard;
                pending::<Result<String, NativePortableEventError>>().await
            }
        }
    })
    .unwrap();
    let suspended = captures.0.lock()[1]
        .suspend_portable_waterfall(
            lookup_contract(),
            cordis_core::event::Routing::Unscoped,
            Lookup::encode_args("dispose".into()).unwrap(),
        )
        .unwrap();
    let caller = tokio::spawn(suspended.suspend());
    entered.notified().await;
    caller.abort();
    let _ = caller.await;
    while !cancelled.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }

    let disposing = {
        let fiber = fibers[1].clone();
        tokio::spawn(async move { fiber.dispose().await })
    };
    tokio::task::yield_now().await;
    assert!(
        !disposing.is_finished(),
        "dispose crossed the generation barrier before cancelled work joined"
    );
    {
        let (released, wake) = &*release;
        *released.lock() = true;
        wake.notify_all();
    }
    disposing.await.unwrap().unwrap();
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(listener.remove());

    fibers[0].dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}

#[tokio::test]
async fn native_around_preserves_codec_error_identity() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["around", "caller"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let around = contexts[0]
        .on_native_around::<Lookup, _, _>(ListenerOptions::default(), |_, _| async move {
            Err(NativePortableEventError::Codec(NativePortableCodecError {
                code: "lookup/around-codec".into(),
                message: "around codec refusal".into(),
            }))
        })
        .unwrap();

    let error = contexts[1]
        .waterfall_native::<Lookup, _, _>("start".to_string(), |value| async move { Ok(value) })
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected codec failure to retain its domain identity");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.diagnostic().contains("lookup/around-codec"));
    assert!(failure.diagnostic().contains("around codec refusal"));
    assert!(around.remove());

    let _encoding = contexts[0]
        .on_native_around::<Lookup, _, _>(ListenerOptions::default(), |_, _| async move {
            Ok("invalid-output".to_string())
        })
        .unwrap();
    let error = contexts[1]
        .waterfall_native::<Lookup, _, _>("start".to_string(), |value| async move { Ok(value) })
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected output codec failure to retain its domain identity");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.diagnostic().contains("lookup/invalid-output"));
    assert!(
        failure
            .diagnostic()
            .contains("output violates the generated schema")
    );

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn native_around_preserves_downstream_invocation_failure() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["outer", "downstream", "caller"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let _outer = contexts[0]
        .on_native_around::<Lookup, _, _>(ListenerOptions::default(), |value, next| async move {
            next.call(value).await
        })
        .unwrap();
    let _downstream = contexts[1]
        .on_native_around::<Lookup, _, _>(ListenerOptions::default(), |_, _| async move {
            panic!("downstream portable invocation panic")
        })
        .unwrap();

    let error = contexts[2]
        .waterfall_native::<Lookup, _, _>("start".into(), |value| async move { Ok(value) })
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected the downstream Invocation classification to survive Around");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(
        failure
            .diagnostic()
            .contains("downstream portable invocation panic")
    );

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn native_query_preserves_domain_error_and_panic_classification() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["listener", "caller"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();

    let domain = contexts[0]
        .on_native_query::<Lookup, _, _>(ListenerOptions::default(), |_| async move {
            Err(PortableEventFailure {
                code: "lookup-denied".into(),
                message: "fixture refusal".into(),
            })
        })
        .unwrap();
    let error = contexts[1]
        .query_native::<Lookup>("domain".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected one normalized domain invocation failure");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::ReturnedError);
    assert!(failure.diagnostic().contains("lookup-denied"));
    assert!(failure.diagnostic().contains("fixture refusal"));
    assert!(domain.remove());

    let panicking = contexts[0]
        .on_native_query::<Lookup, _, _>(ListenerOptions::default(), |_| async move {
            panic!("portable listener panic")
        })
        .unwrap();
    let error = contexts[1]
        .query_native::<Lookup>("panic".into())
        .await
        .unwrap_err();
    let NativePortableEventError::Dispatch(DispatchError::Invocation(failure)) = error else {
        panic!("expected one normalized panic invocation failure");
    };
    assert_eq!(failure.kind(), InvocationFailureKind::Panic);
    assert!(failure.diagnostic().contains("portable listener panic"));
    assert!(panicking.remove());

    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn generated_native_observer_and_mapper_are_generation_owned() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let plugin = ForeignPlugin::new("portable-event-plain", Arc::new(Executor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let original = captures.0.lock()[0].clone();
    let observed = Arc::new(AtomicUsize::new(0));
    let observer = Lookup::on_observer(&original, ListenerOptions::default(), {
        let observed = observed.clone();
        move |value| {
            assert_eq!(value, "observed");
            observed.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        }
    })
    .unwrap();
    assert_eq!(
        Lookup::query(&root, "observed".into()).await.unwrap(),
        QueryOutcome::Miss
    );
    assert_eq!(observed.load(Ordering::SeqCst), 1);

    fiber.restart().await.unwrap();
    assert!(!observer.remove());
    assert!(matches!(
        Lookup::on_mapper(&original, ListenerOptions::default(), |value| async {
            Ok(value)
        }),
        Err(NativePortableEventError::StaleGeneration)
    ));
    let replacement = captures.0.lock()[1].clone();
    let mapper = Lookup::on_mapper(
        &replacement,
        ListenerOptions::default(),
        |value| async move { Ok(format!("{value}:mapped")) },
    )
    .unwrap();
    assert_eq!(
        Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
            .await
            .unwrap(),
        "value:mapped"
    );
    assert!(mapper.remove());
    assert_eq!(
        Lookup::waterfall(&root, "value".into(), |value| async move { Ok(value) })
            .await
            .unwrap(),
        "value"
    );
    fiber.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
