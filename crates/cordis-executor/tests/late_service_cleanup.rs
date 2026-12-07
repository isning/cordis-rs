//! Late foreign Service publications still settle consumers before provider close.

use cordis_core::service::{ExecutorLocalContract, ServiceName};
use cordis_core::{Context, FiberState, InjectSpec, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct LateState {
    context: Mutex<Option<ForeignContext>>,
    order: Mutex<Vec<&'static str>>,
    closed: AtomicBool,
}

struct LateExecutor {
    state: Arc<LateState>,
}

impl PluginExecutor for LateExecutor {
    type Config = ();
    type Definition = ();
    type Instance = LateInstance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<LateInstance, Infallible>> {
        let state = self.state.clone();
        Box::pin(async move { Ok(LateInstance { state }) })
    }
}

struct LateInstance {
    state: Arc<LateState>,
}

impl ForeignInstance for LateInstance {
    type Error = Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Infallible>> {
        self.state.order.lock().push("provider.activate");
        self.state.context.lock().replace(context);
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(async move {
            self.state.order.lock().push("provider.close");
            self.state.closed.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

struct Consumer {
    service: ServiceName,
    contract: ExecutorLocalContract,
    state: Arc<LateState>,
    cleanup_entered: Arc<Notify>,
    cleanup_release: Arc<Notify>,
}

impl Plugin for Consumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn inject(&self) -> InjectSpec {
        cordis_core::__internal::require_executor_local(
            InjectSpec::none(),
            self.service.clone(),
            self.contract.clone(),
        )
    }

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Infallible> {
        self.state.order.lock().push("consumer.activate");
        let state = self.state.clone();
        let entered = self.cleanup_entered.clone();
        let release = self.cleanup_release.clone();
        context
            .effect(move || async move {
                state.order.lock().push("consumer.cleanup:start");
                entered.notify_one();
                release.notified().await;
                state.order.lock().push("consumer.cleanup:done");
            })
            .unwrap();
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_after_foreign_activate_waits_for_consumer_cleanup_before_close() {
    let state = Arc::new(LateState::default());
    let executor = Arc::new(LateExecutor {
        state: state.clone(),
    });
    let provider_plugin = ForeignPlugin::new("test/late-provider", executor);
    let provider_definition = Plugin::prepare(&provider_plugin, ()).unwrap();
    let root = Context::new();
    let provider = root
        .spawn(PreparedPlugin::from_input(
            provider_plugin,
            provider_definition,
        ))
        .await
        .unwrap();

    let service = ServiceName::new("test/late-executor-local");
    let contract = ExecutorLocalContract::new("test", "late-v1", "identity");
    let foreign = state.context.lock().clone().unwrap();
    let value = foreign.bind_executor_local_value(contract.clone()).unwrap();
    let _publication = foreign
        .provide_executor_local(service.clone(), contract.clone(), value)
        .unwrap();

    let cleanup_entered = Arc::new(Notify::new());
    let cleanup_release = Arc::new(Notify::new());
    let consumer = root
        .spawn(PreparedPlugin::from_input(
            Consumer {
                service,
                contract,
                state: state.clone(),
                cleanup_entered: cleanup_entered.clone(),
                cleanup_release: cleanup_release.clone(),
            },
            (),
        ))
        .await
        .unwrap();
    assert_eq!(consumer.state(), FiberState::Active);

    let disposing = tokio::spawn(async move { provider.dispose().await });
    cleanup_entered.notified().await;
    assert!(
        !state.closed.load(Ordering::SeqCst),
        "foreign close must wait for the late publication's consumer cleanup"
    );
    cleanup_release.notify_one();
    disposing.await.unwrap().unwrap();
    assert_eq!(consumer.ready().await.unwrap(), FiberState::Pending);
    assert_eq!(
        *state.order.lock(),
        [
            "provider.activate",
            "consumer.activate",
            "consumer.cleanup:start",
            "consumer.cleanup:done",
            "provider.close",
        ]
    );
}
