//! Role-specific Event probes using the same catalog and graph as the D7 run.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::event::{DispatchError, ListenerOptions, PortableEventFailure, QueryOutcome};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::NativePortableEventError;
use cordis_js_exact_prototype::V8GuestConfig;
use cordis_loader::LoadPlanBuilder;
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use cordis_wasm_prototype::{
    ValueNode as WasmValueNode, WasmExecutor, WasmOutputService, WasmResourceSnapshot,
};
use parking_lot::Mutex;
use serde_json::json;

use crate::portable_event_matrix_t106::{
    EventExecutor, FiberCapture, Language, Lookup, NativeConsumer, NativeWaterfallConsumer,
    add_event_entry, assert_v8_zero, capture, identity,
};

#[derive(Clone, Copy)]
enum PlainRole {
    Observer,
    Mapper,
}

impl PlainRole {
    fn is_mapper(self) -> bool {
        matches!(self, Self::Mapper)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Observer => "observer",
            Self::Mapper => "mapper",
        }
    }
}

struct NativePlainProvider {
    role: PlainRole,
    calls: Arc<AtomicUsize>,
}

impl Plugin for NativePlainProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        match self.role {
            PlainRole::Observer => {
                let calls = self.calls.clone();
                Lookup::on_observer(&ctx, ListenerOptions::default(), move |value| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if value == "observe-error" {
                            return Err(PortableEventFailure {
                                code: "lookup/native-observed".into(),
                                message: "native observer received the arguments".into(),
                            });
                        }
                        Ok(())
                    }
                })?;
            }
            PlainRole::Mapper => {
                Lookup::on_mapper(&ctx, ListenerOptions::default(), |value| async move {
                    Ok(format!("{value}:native-mapped"))
                })?;
            }
        }
        Ok(())
    }
}

// Existing generated query consumers require an Answer. Seat a responder
// after the Observer so each query must first pass through the Observer.
struct ObserverAnswer;

impl Plugin for ObserverAnswer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = NativePortableEventError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Self::ApplyError> {
        Lookup::on_query(&ctx, ListenerOptions::default(), |input| async move {
            Ok(Some(format!("answer:{input}")))
        })?;
        Ok(())
    }
}

#[derive(Clone)]
struct PlainProbe {
    role: PlainRole,
    provider: EventExecutor,
    consumer: EventExecutor,
    provider_fiber: FiberCapture,
    consumer_fiber: FiberCapture,
    answer_fiber: Option<FiberCapture>,
    expected_wasm_callbacks: u64,
    native_calls: Arc<AtomicUsize>,
    native_output: Arc<Mutex<Option<String>>>,
}

impl Plugin for PlainProbe {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let observer = matches!(self.role, PlainRole::Observer);
        let (consumer_label, input, actual) = match &self.consumer {
            EventExecutor::Rust => ("rust", "rust", self.native_output.lock().clone().unwrap()),
            EventExecutor::JavaScript(executor, _) => (
                "v8",
                "v8",
                executor.snapshot().last_trace().unwrap()[if observer {
                    "portableEvent"
                } else {
                    "portableEventWaterfall"
                }]
                .as_str()
                .unwrap()
                .into(),
            ),
            EventExecutor::Wasm(_) => {
                let output = ctx.try_service::<WasmOutputService>().unwrap();
                let WasmValueNode::Text(output) = &output.0.nodes[0] else {
                    panic!("generated Wasm waterfall must publish its text result");
                };
                (
                    "wasm",
                    if observer { "from-wasm-event" } else { "wasm" },
                    output.clone(),
                )
            }
        };
        let provider_label = match &self.provider {
            EventExecutor::Rust => "native",
            EventExecutor::JavaScript(..) => "v8",
            EventExecutor::Wasm(_) => "wasm",
        };
        let expected = if self.role.is_mapper() {
            format!("{consumer_label}-tail:{input}:{provider_label}-mapped")
        } else {
            match &self.provider {
                EventExecutor::Rust => assert_eq!(self.native_calls.load(Ordering::SeqCst), 1),
                EventExecutor::JavaScript(executor, _) => {
                    assert_eq!(executor.successful_event_query_callbacks(), 1);
                }
                EventExecutor::Wasm(executor) => {
                    assert_eq!(
                        executor.observer().successful_plain_event_callbacks(),
                        self.expected_wasm_callbacks
                    );
                }
            }
            let Err(NativePortableEventError::Dispatch(DispatchError::Invocation(failure))) =
                Lookup::query(&ctx, "observe-error".into()).await
            else {
                panic!("Observer must receive the generated query arguments");
            };
            assert_eq!(
                failure.portable_failure().unwrap().code,
                format!("lookup/{provider_label}-observed"),
            );
            let registration = match &self.provider {
                EventExecutor::Rust => None,
                EventExecutor::JavaScript(executor, _) => {
                    Some(executor.portable_event_registrations().await.unwrap()[0].clone())
                }
                EventExecutor::Wasm(executor) => {
                    Some(executor.observer().event_registrations()[0].clone())
                }
            };
            assert!(failure.registration_id().is_some());
            if let Some(registration) = registration {
                assert_eq!(failure.registration_id(), Some(&registration));
            }
            format!("answer:{input}")
        };
        assert_eq!(actual, expected);

        let consumer = self.consumer_fiber.lock().clone().unwrap();
        let provider = self.provider_fiber.lock().clone().unwrap();
        consumer.dispose().await.unwrap();
        if let Some(answer_fiber) = &self.answer_fiber {
            let answer = answer_fiber.lock().clone().unwrap();
            answer.dispose().await.unwrap();
        }
        provider.dispose().await.unwrap();
        assert_eq!(
            Lookup::query(&ctx, "observe-error".into()).await.unwrap(),
            QueryOutcome::Miss
        );
        for executor in [&self.consumer, &self.provider] {
            match executor {
                EventExecutor::Rust => {}
                EventExecutor::JavaScript(executor, _) => {
                    executor.release_owner_lease().await.unwrap();
                    assert_v8_zero(executor);
                }
                EventExecutor::Wasm(executor) => {
                    assert_eq!(
                        executor.observer().resources(),
                        WasmResourceSnapshot::default()
                    );
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn register_plain_event_matrix(
    catalog: &mut PreparedTargetCatalogBuilder,
    plan: &mut LoadPlanBuilder,
) -> Vec<cordis_loader::EntryId> {
    let mut parent = plan
        .add_group(None, cordis_loader::EntryGroup::new("plain-event-matrix"))
        .unwrap();
    let wasm = Arc::new(WasmExecutor::new().unwrap());
    let mut probes = Vec::new();
    let mut wasm_callbacks = 0;
    for role in [PlainRole::Observer, PlainRole::Mapper] {
        for provider in Language::ALL {
            for consumer in Language::ALL {
                let key = format!(
                    "plain-event-matrix/{}/{}/{}",
                    role.label(),
                    provider.label(),
                    consumer.label()
                );
                wasm_callbacks += u64::from(provider == Language::Wasm);
                let provider = EventExecutor::new(provider, &format!("{key}/provider"), &wasm);
                let consumer = EventExecutor::new(consumer, &format!("{key}/consumer"), &wasm);
                let native_calls = Arc::new(AtomicUsize::new(0));
                let calls = native_calls.clone();
                let native_output = Arc::new(Mutex::new(None));
                let output = native_output.clone();
                let (provider_id, provider_fiber) = provider.add(
                    catalog,
                    plan,
                    &parent,
                    &format!("{key}/provider"),
                    move |fiber| {
                        capture(
                            NativePlainProvider {
                                role,
                                calls: calls.clone(),
                            },
                            (),
                            fiber,
                        )
                    },
                    move |domain| {
                        V8GuestConfig::portable_event_plain_listener(domain, role.is_mapper())
                    },
                    if role.is_mapper() {
                        "portable-event-mapper"
                    } else {
                        "portable-event-observer"
                    },
                );
                let (consumer_parent, answer_fiber) = if role.is_mapper() {
                    (provider_id, None)
                } else {
                    let fiber = FiberCapture::default();
                    let answer = fiber.clone();
                    let answer_key = format!("{key}/answer");
                    let answer_id = add_event_entry(
                        catalog,
                        plan,
                        Some(&provider_id),
                        identity(&answer_key),
                        json!({"key": answer_key}),
                        move || capture(ObserverAnswer, (), &answer),
                    );
                    (answer_id, Some(fiber))
                };
                let (consumer_id, consumer_fiber) = consumer.add(
                    catalog,
                    plan,
                    &consumer_parent,
                    &format!("{key}/consumer"),
                    move |fiber| {
                        if role.is_mapper() {
                            capture(NativeWaterfallConsumer(output.clone()), (), fiber)
                        } else {
                            capture(NativeConsumer(output.clone()), (), fiber)
                        }
                    },
                    move |domain| {
                        if role.is_mapper() {
                            V8GuestConfig::portable_event_waterfall_consumer(domain)
                        } else {
                            V8GuestConfig::portable_event_query_consumer(domain)
                        }
                    },
                    if role.is_mapper() {
                        "portable-event-waterfall"
                    } else {
                        "portable-event-query"
                    },
                );
                let probe = PlainProbe {
                    role,
                    provider,
                    consumer,
                    provider_fiber,
                    consumer_fiber,
                    answer_fiber,
                    expected_wasm_callbacks: wasm_callbacks,
                    native_calls,
                    native_output,
                };
                parent = add_event_entry(
                    catalog,
                    plan,
                    Some(&consumer_id),
                    identity(&key),
                    json!({"key": key}),
                    move || PreparedPlugin::from_input(probe.clone(), ()),
                );
                probes.push(parent.clone());
            }
        }
    }
    probes
}
