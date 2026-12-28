//! Portable Event registration retains Core refusal identity during generation closure.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use cordis_core::event::{
    ListenerOptions, ListenerRegistrationError, Next, PortableEventContract, PortableEventFailure,
};
use cordis_core::service::{PortableContract, ValuePacket};
use cordis_core::{Context, Event, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignEventRegistrationError, ForeignHandleError,
    ForeignInstance, ForeignPlugin, PluginExecutor,
};
use harness::cordis_test;
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::oneshot;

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

fn contract_with_digest(digest: u8) -> PortableEventContract {
    PortableEventContract::new(
        "cordis.test.registration-race",
        PortableContract::new("cordis.test", "events", "args", "1.0.0", [digest; 32]).unwrap(),
        PortableContract::new("cordis.test", "events", "output", "1.0.0", [32; 32]).unwrap(),
    )
    .unwrap()
}

struct NamedProbeEvent;

impl Event for NamedProbeEvent {
    const NAME: &'static str = "cordis.test.foreign.named-probe";
    type Args = u32;
    type Output = u32;
}

cordis_test! {
    async fn disposal_after_generation_snapshot_refuses_registration_as_inactive_context() {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let plugin = ForeignPlugin::new(
            "portable-event-registration-race",
            Arc::new(Executor(captures.clone())),
        );
        let input = Plugin::prepare(&plugin, ()).unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let context = captures.0.lock().pop().unwrap();
        let attempt = context.portable_event_registration_attempt().unwrap();
        let (resume, disposed) = oneshot::channel();
        let register = tokio::spawn(async move {
            disposed.await.expect("generation disposal completed");
            attempt.on_query(
                contract_with_digest(31),
                Arc::new(|_args: ValuePacket| async {
                    Ok::<Option<ValuePacket>, PortableEventFailure>(None)
                }),
                ListenerOptions::default(),
            )
        });

        fiber.dispose().await.unwrap();
        resume.send(()).unwrap();
        let error = match register.await.unwrap() {
            Ok(_) => panic!("registration cannot commit after completed generation disposal"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            ForeignEventRegistrationError::Registration(ListenerRegistrationError::InactiveContext)
        ));
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    }

    async fn contract_conflict_crosses_the_executor_as_a_structured_registration_error() {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let plugin = ForeignPlugin::new(
            "portable-event-registration-contract",
            Arc::new(Executor(captures.clone())),
        );
        let input = Plugin::prepare(&plugin, ()).unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let context = captures.0.lock().pop().unwrap();
        let endpoint = || {
            Arc::new(|_args: ValuePacket| async {
                Ok::<Option<ValuePacket>, PortableEventFailure>(None)
            })
        };
        let _registration = context
            .on_portable_query(
                contract_with_digest(31),
                endpoint(),
                ListenerOptions::default(),
            )
            .unwrap();

        let error = match context.on_portable_query(
            contract_with_digest(33),
            endpoint(),
            ListenerOptions::default(),
        ) {
            Ok(_) => panic!("incompatible contract must be refused"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            ForeignEventRegistrationError::Registration(
                ListenerRegistrationError::EventContractMismatch { event }
            ) if event == "cordis.test.registration-race"
        ));

        fiber.dispose().await.unwrap();
        assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    }

    async fn foreign_emit_named_routes_unfiltered_and_selected_listeners_and_stales_on_dispose() {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let plugin = ForeignPlugin::new(
            "foreign-emit-named",
            Arc::new(Executor(captures.clone())),
        );
        let input = Plugin::prepare(&plugin, ()).unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let fctx = captures.0.lock().pop().unwrap();

        let seen_a = Arc::new(AtomicU32::new(0));
        let seen_b = Arc::new(AtomicU32::new(0));
        let seen_a_cb = Arc::clone(&seen_a);
        let _reg_a = fctx
            .on_dynamic_named::<NamedProbeEvent, _, _, _, _, _, _>(
                "dyn/named".to_owned(),
                move |_ctx, v| {
                    let seen_a_cb = Arc::clone(&seen_a_cb);
                    async move {
                        seen_a_cb.fetch_add(v, Ordering::SeqCst);
                        Ok::<Option<u32>, Infallible>(None)
                    }
                },
                |_ctx, v, next: Next<NamedProbeEvent>| async move { next.call(v).await },
                ListenerOptions::default(),
            )
            .expect("listener A registers");
        let seen_b_cb = Arc::clone(&seen_b);
        let reg_b = fctx
            .on_dynamic_named::<NamedProbeEvent, _, _, _, _, _, _>(
                "dyn/named".to_owned(),
                move |_ctx, v| {
                    let seen_b_cb = Arc::clone(&seen_b_cb);
                    async move {
                        seen_b_cb.fetch_add(v * 10, Ordering::SeqCst);
                        Ok::<Option<u32>, Infallible>(None)
                    }
                },
                |_ctx, v, next: Next<NamedProbeEvent>| async move { next.call(v).await },
                ListenerOptions::default(),
            )
            .expect("listener B registers");

        fctx.emit_named::<NamedProbeEvent>("dyn/named".to_owned(), 2, None)
            .await
            .expect("unfiltered emit_named succeeds");
        assert_eq!(seen_a.load(Ordering::SeqCst), 2);
        assert_eq!(seen_b.load(Ordering::SeqCst), 20);

        let only_b = [reg_b.correlation_id()];
        fctx.emit_named::<NamedProbeEvent>("dyn/named".to_owned(), 3, Some(&only_b))
            .await
            .expect("selected emit_named succeeds");
        assert_eq!(seen_a.load(Ordering::SeqCst), 2);
        assert_eq!(seen_b.load(Ordering::SeqCst), 50);

        fiber.dispose().await.expect("fiber disposes");
        assert_eq!(
            fctx.emit_named::<NamedProbeEvent>("dyn/named".to_owned(), 1, None)
                .await,
            Err(ForeignHandleError::StaleGeneration)
        );
    }
}
