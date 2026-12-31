use super::{
    PortableAdmissionProbe, PortableAdmissionPublishProbe, PortableCleanupProbe,
    PortableCompletionProbe, PortableContract, PortableExecutionDomain, PortableResultProbe,
    PortableServiceError, PortableValueNode, Service, ServiceName, ValuePacket, portable_endpoint,
};
use crate::capability::PortableCapabilityError;
use crate::context::ForeignContextCapability;
#[cfg(not(target_family = "wasm"))]
use crate::test_harness as harness;
use crate::{Context, Plugin, PreparedChange, PreparedPlugin};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Captures {
    foreign: Mutex<Vec<ForeignContextCapability>>,
    native: Mutex<Vec<Context>>,
}
impl Captures {
    fn clear(&self) {
        self.foreign.lock().clear();
        self.native.lock().clear();
    }
}

struct Capture(Arc<Captures>);

impl Plugin for Capture {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Infallible> {
        let foreign = ForeignContextCapability::capture(&context)
            .expect("apply generation is open while its Context is captured");
        assert_eq!(
            foreign.bind_portable_execution_domain(PortableExecutionDomain::reentrant()),
            Ok(())
        );
        self.0.foreign.lock().push(foreign);
        self.0.native.lock().push(context);
        Ok(())
    }
}

struct CaptureTwice(Arc<Mutex<Vec<ForeignContextCapability>>>);

impl Plugin for CaptureTwice {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), Infallible> {
        let first = ForeignContextCapability::capture(&context).unwrap();
        let second = ForeignContextCapability::capture(&context).unwrap();
        self.0.lock().extend([first, second]);
        Ok(())
    }
}

struct NativeControl;

impl Service for NativeControl {
    const NAME: &'static str = "cordis.test.native-lock-order";
}

fn portable_test_contract(name: &str) -> PortableContract {
    PortableContract::new("cordis.test", "domain", name, "1.0.0", [41; 32]).unwrap()
}

crate::test_harness::cordis_test! {
async fn execution_domain_binding_is_shared_by_every_capture_of_one_generation() {
    let root = Context::new();
    let captures = Arc::new(Mutex::new(Vec::new()));
    let _fiber = root
        .spawn(PreparedPlugin::from_input(
            CaptureTwice(captures.clone()),
            (),
        ))
        .await
        .unwrap();
    let contexts = captures.lock().clone();
    let domain = PortableExecutionDomain::serialized();

    assert_eq!(
        contexts[0].bind_portable_execution_domain(domain.clone()),
        Ok(())
    );
    assert_eq!(
        contexts[1].bind_portable_execution_domain(PortableExecutionDomain::serialized()),
        Err(PortableCapabilityError::ExecutionDomainBindingConflict)
    );
    assert_eq!(contexts[1].bind_portable_execution_domain(domain), Ok(()));

    let name = ServiceName::new("cordis.test.shared-domain");
    let contract = portable_test_contract("shared");
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
        )
        .unwrap();
    let reference = contexts[1].try_portable(&name, &contract).unwrap();
    assert!(matches!(
        reference
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit]
            })
            .await,
        Err(PortableServiceError::ExecutionDomainReentryUnsupported { .. })
    ));
    captures.lock().clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn binding_through_one_capture_becomes_visible_to_all_generation_captures() {
    let root = Context::new();
    let captures = Arc::new(Mutex::new(Vec::new()));
    let _fiber = root
        .spawn(PreparedPlugin::from_input(
            CaptureTwice(captures.clone()),
            (),
        ))
        .await
        .unwrap();
    let contexts = captures.lock().clone();
    let name = ServiceName::new("cordis.test.cross-capture-binding");
    let contract = portable_test_contract("cross-capture");

    assert!(matches!(
        contexts[0].try_portable(&name, &contract),
        Err(PortableServiceError::ExecutionDomainUnbound)
    ));
    assert_eq!(
        contexts[1].bind_portable_execution_domain(PortableExecutionDomain::reentrant()),
        Ok(())
    );
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
        )
        .unwrap();
    assert!(contexts[1].try_portable(&name, &contract).is_ok());
    captures.lock().clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn restart_retires_the_old_domain_binding_and_opens_an_unbound_generation() {
    let root = Context::new();
    let captures = Arc::new(Mutex::new(Vec::new()));
    let fiber = root
        .spawn(PreparedPlugin::from_input(
            CaptureTwice(captures.clone()),
            (),
        ))
        .await
        .unwrap();
    let old = captures.lock()[0].clone();
    assert_eq!(
        old.bind_portable_execution_domain(PortableExecutionDomain::serialized()),
        Ok(())
    );

    fiber.restart().await.unwrap();
    let all = captures.lock().clone();
    let current = all[2].clone();
    let name = ServiceName::new("cordis.test.restarted-domain");
    let contract = portable_test_contract("restart");

    assert_eq!(
        old.bind_portable_execution_domain(PortableExecutionDomain::serialized()),
        Err(PortableCapabilityError::StaleGeneration)
    );
    assert!(matches!(
        old.try_portable(&name, &contract),
        Err(PortableServiceError::StaleGeneration)
    ));
    assert!(matches!(
        current.try_portable(&name, &contract),
        Err(PortableServiceError::ExecutionDomainUnbound)
    ));
    assert_eq!(
        current.bind_portable_execution_domain(PortableExecutionDomain::reentrant()),
        Ok(())
    );
    let _publication = current
        .provide_portable(
            name,
            contract,
            portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
        )
        .unwrap();
    captures.lock().clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn era_replacement_and_portable_admission_share_gate_then_journal_order() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let contexts = captures.foreign.lock().clone();
    let name = ServiceName::new("cordis.test.portable-era-order");
    let contract =
        PortableContract::new("cordis.test", "portable", "era-order", "1.0.0", [32; 32]).unwrap();
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
        )
        .unwrap();
    let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    *crate::fiber::ERA_JOURNAL_PROBE.lock() = Some(Arc::new(crate::fiber::EraJournalProbe {
        target: provider.id(),
        reached: reached.clone(),
        resume: resume.clone(),
    }));
    struct EraProbeReset;
    impl Drop for EraProbeReset {
        fn drop(&mut self) {
            *crate::fiber::ERA_JOURNAL_PROBE.lock() = None;
        }
    }
    let _reset = EraProbeReset;

    let replacement = tokio::spawn({
        let provider = provider.clone();
        async move {
            provider
                .era_swap(PreparedChange::from_input::<Capture>(()))
                .await
        }
    });
    tokio::task::spawn_blocking(move || reached.wait())
        .await
        .unwrap();
    let invocation = tokio::spawn(async move {
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
    });
    tokio::task::yield_now().await;
    tokio::task::spawn_blocking(move || resume.wait())
        .await
        .unwrap();

    let successor = tokio::time::timeout(std::time::Duration::from_secs(2), replacement)
        .await
        .expect("era replacement cannot deadlock portable admission")
        .unwrap()
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), invocation)
            .await
            .expect("portable admission observes the committed replacement")
            .unwrap(),
        Err(PortableServiceError::StaleOccurrence { .. })
    ));
    successor.dispose().await.unwrap();
    consumer.dispose().await.unwrap();
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn consumer_close_between_validation_and_provider_admission_refuses_callback() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let contexts = captures.foreign.lock().clone();
    let name = ServiceName::new("cordis.test.bilateral-admission");
    let contract = PortableContract::new(
        "cordis.test",
        "portable",
        "bilateral-admission",
        "1.0.0",
        [19; 32],
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = calls.clone();
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(move |packet: ValuePacket| {
                callback_calls.fetch_add(1, Ordering::SeqCst);
                async move { Ok(packet) }
            }),
        )
        .unwrap();
    let endpoint = contexts[1].try_portable(&name, &contract).unwrap();

    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    *root.root.services.portable_probes.admission.lock() = Some(Arc::new(PortableAdmissionProbe {
        reached: reached.clone(),
        resume: resume.clone(),
    }));

    let invocation = tokio::spawn(async move {
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
    });
    tokio::task::spawn_blocking(move || reached.wait())
        .await
        .unwrap();
    consumer.dispose().await.unwrap();
    tokio::task::spawn_blocking(move || resume.wait())
        .await
        .unwrap();

    assert!(matches!(
        invocation.await.unwrap(),
        Err(PortableServiceError::StaleGeneration)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    provider.dispose().await.unwrap();
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn portable_admission_and_native_set_share_gate_then_store_order() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let foreign = captures.foreign.lock().clone();
    let native = captures.native.lock().clone();
    let name = ServiceName::new("cordis.test.portable-lock-order");
    let contract =
        PortableContract::new("cordis.test", "portable", "lock-order", "1.0.0", [23; 32]).unwrap();
    let _portable = foreign[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
        )
        .unwrap();
    let native_publication = native[0].provide(Arc::new(NativeControl)).unwrap();
    let endpoint = foreign[1].try_portable(&name, &contract).unwrap();

    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    *root.root.services.portable_probes.admission_publish.lock() =
        Some(Arc::new(PortableAdmissionPublishProbe {
            reached: reached.clone(),
            resume: resume.clone(),
        }));

    let invocation = tokio::spawn(async move {
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
    });
    tokio::task::spawn_blocking(move || reached.wait())
        .await
        .unwrap();

    // Admission owns the provider generation gate but has not yet entered
    // ServiceStore. A native set must wait at that same gate without
    // retaining ServiceStore, otherwise resuming admission deadlocks.
    let set = tokio::task::spawn_blocking(move || native_publication.set(Arc::new(NativeControl)));
    tokio::task::yield_now().await;
    tokio::task::spawn_blocking(move || resume.wait())
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), invocation)
        .await
        .expect("portable admission is not deadlocked by native set")
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), set)
        .await
        .expect("native set completes after portable admission")
        .unwrap()
        .unwrap();
    provider.dispose().await.unwrap();
    consumer.dispose().await.unwrap();
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn portable_admission_and_native_remove_share_gate_then_store_order() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let foreign = captures.foreign.lock().clone();
    let native = captures.native.lock().clone();
    let name = ServiceName::new("cordis.test.portable-lock-order-remove");
    let contract = PortableContract::new(
        "cordis.test",
        "portable",
        "lock-order-remove",
        "1.0.0",
        [24; 32],
    )
    .unwrap();
    let _portable = foreign[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
        )
        .unwrap();
    let native_publication = native[0].provide(Arc::new(NativeControl)).unwrap();
    let endpoint = foreign[1].try_portable(&name, &contract).unwrap();

    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    *root.root.services.portable_probes.admission_publish.lock() =
        Some(Arc::new(PortableAdmissionPublishProbe {
            reached: reached.clone(),
            resume: resume.clone(),
        }));

    let invocation = tokio::spawn(async move {
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
    });
    tokio::task::spawn_blocking(move || reached.wait())
        .await
        .unwrap();
    let remove = tokio::task::spawn_blocking(move || native_publication.remove());
    tokio::task::yield_now().await;
    tokio::task::spawn_blocking(move || resume.wait())
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), invocation)
        .await
        .expect("portable admission is not deadlocked by native removal")
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), remove)
        .await
        .expect("native removal completes after portable admission")
        .unwrap()
        .unwrap();
    provider.dispose().await.unwrap();
    consumer.dispose().await.unwrap();
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn successful_invocation_joins_callback_task_before_releasing_occurrence() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let contexts = captures.foreign.lock().clone();
    let name = ServiceName::new("cordis.test.portable-completion");
    let contract =
        PortableContract::new("cordis.test", "portable", "completion", "1.0.0", [29; 32]).unwrap();
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
        )
        .unwrap();
    let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
    let reached = Arc::new(tokio::sync::Semaphore::new(0));
    let resume = Arc::new(tokio::sync::Semaphore::new(0));
    let finished = Arc::new(tokio::sync::Semaphore::new(0));
    *root.root.services.portable_probes.completion.lock() =
        Some(Arc::new(PortableCompletionProbe {
            reached: reached.clone(),
            resume,
            finished: finished.clone(),
        }));

    let invocation = tokio::spawn(async move {
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
    });
    reached.acquire().await.unwrap().forget();
    invocation.await.unwrap().unwrap();
    finished
        .try_acquire()
        .expect("invoke joins the completion task before releasing ownership")
        .forget();

    provider.dispose().await.unwrap();
    consumer.dispose().await.unwrap();
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn t105_provider_drift_preserves_accepted_settlement() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let contexts = captures.foreign.lock().clone();
    let name = ServiceName::new("cordis.test.portable-completion-dispose");
    let contract = PortableContract::new(
        "cordis.test",
        "portable",
        "completion-dispose",
        "1.0.0",
        [30; 32],
    )
    .unwrap();
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|_: ValuePacket| async move {
                Ok(ValuePacket {
                    root: 0,
                    nodes: vec![PortableValueNode::Signed(105)],
                })
            }),
        )
        .unwrap();
    let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
    let completion_reached = Arc::new(tokio::sync::Semaphore::new(0));
    let completion_resume = Arc::new(tokio::sync::Semaphore::new(0));
    let completion_finished = Arc::new(tokio::sync::Semaphore::new(0));
    *root.root.services.portable_probes.completion.lock() =
        Some(Arc::new(PortableCompletionProbe {
            reached: completion_reached.clone(),
            resume: completion_resume,
            finished: completion_finished.clone(),
        }));
    let result_reached = Arc::new(tokio::sync::Semaphore::new(0));
    let result_resume = Arc::new(tokio::sync::Semaphore::new(0));
    *root.root.services.portable_probes.result.lock() = Some(Arc::new(PortableResultProbe {
        reached: result_reached.clone(),
        resume: result_resume.clone(),
    }));

    let retained = contexts[1].try_portable(&name, &contract).unwrap();
    let invocation = tokio::spawn(async move {
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
    });
    completion_reached.acquire().await.unwrap().forget();
    result_reached.acquire().await.unwrap().forget();

    let disposal = tokio::spawn(async move { provider.dispose().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), disposal)
        .await
        .expect("provider terminal barrier joins the admitted callback")
        .unwrap()
        .unwrap();
    completion_finished
        .try_acquire()
        .expect("callback task is gone before the provider barrier completes")
        .forget();

    *root.root.services.portable_probes.completion.lock() = None;
    *root.root.services.portable_probes.result.lock() = None;
    let replacement = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let replacement_context = captures.foreign.lock()[2].clone();
    let replacement_packet = ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Signed(205)],
    };
    let returned = replacement_packet.clone();
    let _replacement_publication = replacement_context
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(move |_: ValuePacket| {
                let returned = returned.clone();
                async move { Ok(returned) }
            }),
        )
        .unwrap();
    let fresh = contexts[1].try_portable(&name, &contract).unwrap();
    assert_eq!(
        fresh
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit]
            })
            .await
            .unwrap(),
        replacement_packet
    );
    assert!(
        matches!(retained.invoke(ValuePacket { root: 0, nodes: vec![PortableValueNode::Unit] }).await,
        Err(PortableServiceError::StaleOccurrence { service }) if service == name)
    );
    result_resume.add_permits(1);
    let settled = invocation.await.unwrap().unwrap();
    assert_eq!(
        settled,
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Signed(105)]
        },
        "old accepted settlement must not rebind to replacement"
    );
    assert_eq!(
        completion_finished.available_permits(),
        0,
        "callback cleanup occurs exactly once"
    );
    replacement.dispose().await.unwrap();
    consumer.dispose().await.unwrap();
    assert!(root.runtime_snapshot().services().is_empty());
    assert!(
        root.runtime_snapshot()
            .fibers()
            .iter()
            .all(|f| f.role() != crate::lifecycle::FiberRole::Ordinary)
    );
    println!(
        "operation=settlement old=105 replacement=205 stale=StaleOccurrence cleanup=1 services=0 ordinary_fibers=0"
    );
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn cancelled_invoker_cannot_abandon_claimed_callback_cleanup() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let contexts = captures.foreign.lock().clone();
    let name = ServiceName::new("cordis.test.portable-cancelled-cleanup");
    let contract = PortableContract::new(
        "cordis.test",
        "portable",
        "cancelled-cleanup",
        "1.0.0",
        [33; 32],
    )
    .unwrap();
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|packet: ValuePacket| async move { Ok(packet) }),
        )
        .unwrap();
    let endpoint = contexts[1].try_portable(&name, &contract).unwrap();
    let cleanup_reached = Arc::new(tokio::sync::Semaphore::new(0));
    let cleanup_resume = Arc::new(tokio::sync::Semaphore::new(0));
    *root.root.services.portable_probes.cleanup.lock() = Some(Arc::new(PortableCleanupProbe {
        reached: cleanup_reached.clone(),
        resume: cleanup_resume.clone(),
    }));

    let invocation = tokio::spawn(async move {
        endpoint
            .invoke(ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            })
            .await
    });
    cleanup_reached.acquire().await.unwrap().forget();
    invocation.abort();
    assert!(invocation.await.unwrap_err().is_cancelled());

    let mut disposal = tokio::spawn(async move { provider.dispose().await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut disposal)
            .await
            .is_err(),
        "provider barrier must retain the replacement cleanup obligation"
    );
    cleanup_resume.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(2), disposal)
        .await
        .expect("framework-owned cleanup completes after caller cancellation")
        .unwrap()
        .unwrap();
    consumer.dispose().await.unwrap();
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn cancelling_pending_invocation_keeps_callback_owned_by_provider() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let contexts = captures.foreign.lock().clone();
    let name = ServiceName::new("cordis.test.portable-cancel-pending");
    let contract = PortableContract::new(
        "cordis.test",
        "portable",
        "cancel-pending",
        "1.0.0",
        [34; 32],
    )
    .unwrap();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let callback_started = started.clone();
    let (retired, mut wait_retired) = tokio::sync::oneshot::channel::<()>();
    let retired = Mutex::new(Some(retired));
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(move |_packet: ValuePacket| {
                let retired = retired.lock().take().unwrap();
                let started = callback_started.clone();
                async move {
                    started.add_permits(1);
                    std::future::pending::<()>().await;
                    drop(retired);
                    unreachable!()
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
    started.acquire().await.unwrap().forget();
    invocation.abort();
    assert!(invocation.await.unwrap_err().is_cancelled());
    assert_eq!(
        wait_retired.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), provider.dispose())
        .await
        .expect("provider disposal must join the callback")
        .unwrap();
    assert!(wait_retired.await.is_err());
    consumer.dispose().await.unwrap();
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn callback_panic_is_reported_as_provider_panic_not_staleness() {
    let root = Context::new();
    let captures = Arc::new(Captures::default());
    let provider = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let consumer = root
        .spawn(PreparedPlugin::from_input(Capture(captures.clone()), ()))
        .await
        .unwrap();
    let contexts = captures.foreign.lock().clone();
    let name = ServiceName::new("cordis.test.portable-panic");
    let contract =
        PortableContract::new("cordis.test", "portable", "panic", "1.0.0", [31; 32]).unwrap();
    let _publication = contexts[0]
        .provide_portable(
            name.clone(),
            contract.clone(),
            portable_endpoint(|_packet: ValuePacket| async move {
                panic!("portable callback exploded")
            }),
        )
        .unwrap();
    let endpoint = contexts[1].try_portable(&name, &contract).unwrap();

    let error = endpoint
        .invoke(ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unit],
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        PortableServiceError::ProviderPanicked { ref diagnostic }
            if diagnostic.contains("portable callback exploded")
    ));
    provider.dispose().await.unwrap();
    consumer.dispose().await.unwrap();
    captures.clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn retirement_joins_the_provider_claimed_effect_return() {
    let root = Context::new();
    let cleanup = crate::effect::normalized_async_cleanup(|| async {});
    let completion = cleanup.completion_receipt();
    let hook = Arc::new(crate::effect::EffectTestCompletionHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    completion.install_test_completion_hook(hook.clone());
    let (token, ()) = crate::gated::push_gated(root.fiber(), cleanup, &mut crate::gated::NoPublish)
        .expect("root admits the portable callback cleanup");
    let provider_claim = root.fiber().remove_disposable(token).unwrap();
    let provider = tokio::spawn(async move {
        crate::effect::execute_cleanup(provider_claim)
            .await
            .finish()
            .await
    });
    hook.reached.notified().await;

    let retirement = super::PortableInvocationRetirement {
        owner: root.fiber().clone(),
        token,
        completion,
        settled: None,
        started: false,
    }
    .finish();
    tokio::pin!(retirement);
    let pending = futures::poll!(&mut retirement).is_pending();
    hook.proceed.notify_one();
    assert!(
        pending,
        "retirement must join the exact provider cleanup return"
    );
    assert!(provider.await.unwrap().is_none());
    retirement.await;
}
}
