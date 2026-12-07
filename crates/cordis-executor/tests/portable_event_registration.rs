//! Portable Event registration retains Core refusal identity during generation closure.

use cordis_core::event::{
    ListenerOptions, ListenerRegistrationError, PortableEventContract, PortableEventFailure,
};
use cordis_core::service::{PortableContract, ValuePacket};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignEventRegistrationError, ForeignInstance, ForeignPlugin,
    PluginExecutor,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::{Arc, Barrier};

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    let context = captures.0.lock()[0].clone();
    let attempt = context.portable_event_registration_attempt().unwrap();
    let resume = Arc::new(Barrier::new(2));
    let register = tokio::task::spawn_blocking({
        let resume = resume.clone();
        move || {
            resume.wait();
            attempt.on_query(
                contract_with_digest(31),
                Arc::new(|_args: ValuePacket| async {
                    Ok::<Option<ValuePacket>, PortableEventFailure>(None)
                }),
                ListenerOptions::default(),
            )
        }
    });

    fiber.dispose().await.unwrap();
    resume.wait();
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

#[tokio::test]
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
    let context = captures.0.lock()[0].clone();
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
            ListenerRegistrationError::RuntimeEventContractMismatch { event }
        ) if event == "cordis.test.registration-race"
    ));

    fiber.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
