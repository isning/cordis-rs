//! Core-owned portable Service endpoint integration.

use cordis_core::service::{
    PortableContract, PortableServiceError, PortableValueNode, ServiceName, ValuePacket,
};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        if let Some(signal) = self.0.take() {
            let _ = signal.send(());
        }
    }
}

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
        assert!(context.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant()
        ));
        self.0.0.lock().push(context);
        Box::pin(async { Ok(()) })
    }
    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(async { Ok(()) })
    }
}

fn contract(interface: &str) -> PortableContract {
    PortableContract::new("cordis.test", "portable", interface, "1.0.0", [7; 32]).unwrap()
}

#[tokio::test]
async fn portable_service_requires_an_explicit_execution_domain_binding() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    struct UnboundExecutor(Arc<Captures>);
    impl PluginExecutor for UnboundExecutor {
        type Config = ();
        type Definition = ();
        type Instance = UnboundInstance;
        type Error = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<UnboundInstance, Infallible>> {
            let captures = self.0.clone();
            Box::pin(async move { Ok(UnboundInstance(captures)) })
        }
    }
    struct UnboundInstance(Arc<Captures>);
    impl ForeignInstance for UnboundInstance {
        type Error = Infallible;
        fn activate(
            &mut self,
            context: ForeignContext,
        ) -> ExecutorFuture<'_, Result<(), Infallible>> {
            self.0.0.lock().push(context);
            Box::pin(async { Ok(()) })
        }
        fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
            Box::pin(async { Ok(()) })
        }
    }
    let plugin = ForeignPlugin::new("unbound", Arc::new(UnboundExecutor(captures.clone())));
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let _fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let context = captures.0.lock()[0].clone();
    let name = ServiceName::new("cordis.test.missing");
    let missing = contract("missing");

    assert!(matches!(
        context.provide_portable(
            name.clone(),
            missing.clone(),
            cordis_core::__internal::portable_endpoint(
                |packet: ValuePacket| async move { Ok(packet) }
            ),
        ),
        Err(PortableServiceError::ExecutionDomainUnbound)
    ));

    assert!(matches!(
        context.try_portable(&name, &missing),
        Err(PortableServiceError::ExecutionDomainUnbound)
    ));
}

#[tokio::test]
async fn core_selects_exact_portable_occurrence_before_invoking_callback() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let provider = contexts[0].clone();
    let consumer = contexts[1].clone();
    let name = ServiceName::new("cordis.test.echo");
    let echo = contract("echo");
    let calls = Arc::new(AtomicUsize::new(0));
    let invoked = calls.clone();
    let _publication = provider
        .provide_portable(
            name.clone(),
            echo.clone(),
            cordis_core::__internal::portable_endpoint(move |mut packet: ValuePacket| {
                invoked.fetch_add(1, Ordering::SeqCst);
                async move {
                    packet.nodes.push(PortableValueNode::Bytes(vec![1, 2, 3]));
                    packet.root = 1;
                    Ok(packet)
                }
            }),
        )
        .unwrap();

    let mismatch = consumer
        .try_portable(&name, &contract("other"))
        .unwrap_err();
    assert!(matches!(
        mismatch,
        PortableServiceError::ContractMismatch { .. }
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "mismatch must precede callback work"
    );

    let endpoint = consumer.try_portable(&name, &echo).unwrap();
    let response = endpoint
        .invoke(ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
        })
        .await
        .unwrap();
    assert_eq!(
        response.nodes[response.root as usize],
        PortableValueNode::Bytes(vec![1, 2, 3])
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let malformed = endpoint
        .invoke(ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Unit,
                PortableValueNode::Sequence(vec![9]),
            ],
        })
        .await;
    assert!(matches!(
        malformed,
        Err(PortableServiceError::InvalidPacket(_))
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "packet validation must precede callback work"
    );

    fibers.remove(0).dispose().await.unwrap();
    assert!(matches!(
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit]
            })
            .await,
        Err(PortableServiceError::StaleOccurrence { .. })
    ));
    fibers.remove(0).dispose().await.unwrap();
}

#[tokio::test]
async fn provider_disposal_cancels_and_joins_an_admitted_callback() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let name = ServiceName::new("cordis.test.blocked");
    let contract = contract("blocked");
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let (dropped_tx, mut dropped_rx) = tokio::sync::oneshot::channel();
    let dropped_tx = Arc::new(Mutex::new(Some(dropped_tx)));
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            cordis_core::__internal::portable_endpoint(move |_packet: ValuePacket| {
                let entered = entered_tx.lock().take().unwrap();
                let dropped = DropSignal(dropped_tx.lock().take());
                async move {
                    let _dropped = dropped;
                    let _ = entered.send(());
                    std::future::pending().await
                }
            }),
        )
        .unwrap();
    let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
    let invocation = tokio::spawn(async move {
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
    });
    entered_rx.await.unwrap();

    fibers.remove(0).dispose().await.unwrap();
    dropped_rx
        .try_recv()
        .expect("callback must already be dropped when provider disposal returns");
    assert!(matches!(
        invocation.await.unwrap(),
        Err(PortableServiceError::StaleOccurrence { .. })
    ));
    fibers.remove(0).dispose().await.unwrap();
    println!("callback_drop_ready_at_dispose_return=true invocation=StaleOccurrence");
}

#[tokio::test]
async fn stale_consumer_generation_is_refused_before_callback_admission() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let name = ServiceName::new("cordis.test.stale-consumer");
    let contract = contract("stale-consumer");
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = calls.clone();
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            cordis_core::__internal::portable_endpoint(move |packet: ValuePacket| {
                callback_calls.fetch_add(1, Ordering::SeqCst);
                async move { Ok(packet) }
            }),
        )
        .unwrap();
    let endpoint = contexts[1].try_portable(&name, &contract).unwrap();

    fibers.remove(1).dispose().await.unwrap();
    assert!(matches!(
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await,
        Err(PortableServiceError::StaleGeneration)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    fibers.remove(0).dispose().await.unwrap();
}

#[tokio::test]
async fn t105_provider_drift_rejects_old_settlement() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let mut fibers = Vec::new();
    for name in ["old", "consumer", "replacement"] {
        let plugin = ForeignPlugin::new(name, Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = captures.0.lock().clone();
    let name = ServiceName::new("cordis.test.t105");
    let contract = contract("t105");
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (dropped_tx, mut dropped_rx) = tokio::sync::oneshot::channel();
    let channels = Arc::new(Mutex::new(Some((entered_tx, release_rx, dropped_tx))));
    let publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            cordis_core::__internal::portable_endpoint(move |packet: ValuePacket| {
                let (entered, release, dropped) = channels.lock().take().unwrap();
                async move {
                    let _cleanup = DropSignal(Some(dropped));
                    entered.send(()).unwrap();
                    let _ = release.await;
                    Ok(packet)
                }
            }),
        )
        .unwrap();
    let old = contexts[1].try_portable(&name, &contract).unwrap();
    let retained = contexts[1].try_portable(&name, &contract).unwrap();
    let packet = || ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Unit],
    };
    let invocation = tokio::spawn(async move {
        old.invoke(ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
        })
        .await
    });
    entered_rx.await.unwrap();
    fibers.remove(0).dispose().await.unwrap();
    dropped_rx
        .try_recv()
        .expect("the old provider joins its invocation before replacement is published");
    drop(publication);
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let _replacement = contexts[2]
        .provide_portable(
            name.clone(),
            contract.clone(),
            cordis_core::__internal::portable_endpoint(move |packet: ValuePacket| {
                called.fetch_add(1, Ordering::SeqCst);
                async move { Ok(packet) }
            }),
        )
        .unwrap();
    assert!(
        release_tx.send(()).is_err(),
        "old callback was joined exactly once"
    );
    assert!(
        matches!(invocation.await.unwrap(), Err(PortableServiceError::StaleOccurrence { service }) if service == name)
    );
    assert!(
        matches!(retained.invoke(packet()).await, Err(PortableServiceError::StaleOccurrence { service }) if service == name)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    contexts[1]
        .try_portable(&name, &contract)
        .unwrap()
        .invoke(packet())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for fiber in fibers {
        fiber.dispose().await.unwrap();
    }
    assert!(root.runtime_snapshot().services().is_empty());
    assert!(
        root.runtime_snapshot()
            .fibers()
            .iter()
            .all(|f| f.role() != cordis_core::lifecycle::FiberRole::Ordinary)
    );
    println!(
        "operation=drift drop_ready_at_dispose_return=true stale=StaleOccurrence cleanup=1 replacement=success services=0 ordinary_fibers=0"
    );
}
