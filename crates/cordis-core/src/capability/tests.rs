use super::*;
use crate::service::PortableValueNode;
#[cfg(not(target_family = "wasm"))]
use crate::test_harness as harness;
use crate::{Context, Plugin, PreparedPlugin};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct StreamCarrierEndpoint {
    admitted: Arc<Mutex<Option<PortableStreamSender>>>,
    admitted_receiver: Arc<Mutex<Option<PortableStreamReceiver>>>,
    reject_sender_once: AtomicBool,
    reject_receiver_once: AtomicBool,
}

impl crate::service::PortableServiceEndpoint for StreamCarrierEndpoint {
    fn invoke(&self, request: ValuePacket) -> crate::service::PortableServiceFuture {
        Box::pin(async move { Ok(request) })
    }

    fn reserve_call(
        &self,
        envelope: &PortableCallEnvelope,
    ) -> Result<crate::service::PortableCallReservation, crate::service::PortableServiceFailure>
    {
        assert_eq!(
            envelope.stream_sender_count() + envelope.stream_receiver_count(),
            1
        );
        let reject = (envelope.stream_sender_count() == 1
            && self.reject_sender_once.swap(false, Ordering::SeqCst))
            || (envelope.stream_receiver_count() == 1
                && self.reject_receiver_once.swap(false, Ordering::SeqCst));
        if reject {
            return Err(crate::service::PortableServiceFailure {
                code: "test/refused".into(),
                message: "refuse before Core commit".into(),
                receipt: None,
                status: None,
            });
        }
        let admitted = self.admitted.clone();
        let admitted_receiver = self.admitted_receiver.clone();
        Ok(crate::service::PortableCallReservation::new(move |call| {
            let (value, owned, borrowed, mut senders, receivers) = call.into_parts();
            assert!(owned.is_empty());
            assert!(borrowed.is_empty());
            if let Some(sender) = senders.pop() {
                admitted.lock().replace(sender);
            }
            if let Some(receiver) = receivers.into_iter().next() {
                admitted_receiver.lock().replace(receiver);
            }
            Box::pin(async move { Ok(value) })
        }))
    }
}

struct CaptureContext(Arc<Mutex<Vec<Context>>>);

impl Plugin for CaptureContext {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, _config: ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, _prepared: &()) -> Result<(), Infallible> {
        self.0.lock().push(context);
        Ok(())
    }
}

fn contract(name: &str, digest: u8) -> PortableContract {
    PortableContract::new("cordis.test", "capability", name, "1.0.0", [digest; 32]).unwrap()
}

fn packet() -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Unit],
    }
}

fn text_packet(value: &str) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Text(value.into())],
    }
}

async fn wait_for_senders(capability: &ForeignContextCapability, count: usize) {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        capability.wait_for_portable_stream_waiters(count, 0),
    )
    .await
    .unwrap_or_else(|_| panic!("expected {count} blocked senders"))
    .unwrap();
}

fn issued(context: &Context, calls: Arc<AtomicUsize>) -> PortableCapabilityOwned {
    let capability = ForeignContextCapability::capture(context).unwrap();
    if matches!(
        capability.portable_execution_domain(),
        Err(crate::service::PortableServiceError::ExecutionDomainUnbound)
    ) {
        capability
            .bind_portable_execution_domain(crate::service::PortableExecutionDomain::reentrant())
            .unwrap();
    }
    let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
        let calls = calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(request)
        }
    });
    capability
        .issue_portable_capability(contract("counter", 1), endpoint)
        .unwrap()
}

fn bound(context: &Context) -> ForeignContextCapability {
    let capability = ForeignContextCapability::capture(context).unwrap();
    capability
        .bind_portable_execution_domain(crate::service::PortableExecutionDomain::reentrant())
        .unwrap();
    capability
}

async fn t111_close_wins_at_issue_admission(restart: bool) {
    let root = Context::new();
    let captures = Arc::new(Mutex::new(Vec::new()));
    let fiber = root
        .spawn(PreparedPlugin::from_input(
            CaptureContext(captures.clone()),
            (),
        ))
        .await
        .unwrap();
    let capability = bound(&captures.lock()[0]);
    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    let probe = CapabilityIssueProbe {
        reached: reached.clone(),
        resume: resume.clone(),
    };
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let issuing = std::thread::spawn(move || {
        CAPABILITY_ISSUE_PROBE.set(Some(probe));
        capability.issue_portable_capability(contract("t111-boundary", 111), endpoint)
    });
    tokio::task::spawn_blocking(move || reached.wait())
        .await
        .unwrap();

    if restart {
        fiber.restart().await.unwrap();
    } else {
        fiber.dispose().await.unwrap();
    }
    tokio::task::spawn_blocking(move || resume.wait())
        .await
        .unwrap();
    assert!(matches!(
        issuing.join().unwrap(),
        Err(PortableCapabilityError::StaleGeneration)
    ));

    let current_context = if restart {
        captures.lock().last().cloned().unwrap()
    } else {
        root.clone()
    };
    let current = ForeignContextCapability::capture(&current_context).unwrap();
    assert_eq!(
        current.portable_capability_snapshot().unwrap(),
        PortableCapabilitySnapshot::default(),
        "losing admission cannot publish a capability occurrence"
    );
    if restart {
        fiber.dispose().await.unwrap();
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    println!(
        "T111 boundary={} stale_generation=1 resources=0 ordinary_fibers=0",
        if restart { "restart" } else { "dispose" }
    );
    captures.lock().clear();
    let _ = root.dispose_fiber_graph_with_outcomes().await;
}

crate::test_harness::cordis_test! {
async fn t111_restart_closes_generation_at_capability_issue_admission() {
    t111_close_wins_at_issue_admission(true).await;
}
}

crate::test_harness::cordis_test! {
async fn t111_dispose_closes_generation_at_capability_issue_admission() {
    t111_close_wins_at_issue_admission(false).await;
}
}

crate::test_harness::cordis_test! {
async fn t111_mutation_accepting_stale_issue_is_detected() {
    let root = Context::new();
    let captures = Arc::new(Mutex::new(Vec::new()));
    let fiber = root
        .spawn(PreparedPlugin::from_input(
            CaptureContext(captures.clone()),
            (),
        ))
        .await
        .unwrap();
    let capability = bound(&captures.lock()[0]);
    fiber
        .fiber
        .t111_mutate_admit_stale_generation
        .store(true, Ordering::SeqCst);
    let reached = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    let probe = CapabilityIssueProbe {
        reached: reached.clone(),
        resume: resume.clone(),
    };
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let issuing = std::thread::spawn(move || {
        CAPABILITY_ISSUE_PROBE.set(Some(probe));
        capability.issue_portable_capability(contract("t111-mutant", 112), endpoint)
    });
    tokio::task::spawn_blocking(move || reached.wait())
        .await
        .unwrap();
    fiber.restart().await.unwrap();
    tokio::task::spawn_blocking(move || resume.wait())
        .await
        .unwrap();
    let _prohibited = issuing
        .join()
        .unwrap()
        .expect("the explicit stale-admission mutant must publish");
    let current_context = captures.lock().last().cloned().unwrap();
    let current = ForeignContextCapability::capture(&current_context).unwrap();
    assert_eq!(current.portable_capability_snapshot().unwrap().resources, 1);
    fiber.dispose().await.unwrap();
    assert_eq!(
        ForeignContextCapability::capture(&root)
            .unwrap()
            .portable_capability_snapshot()
            .unwrap(),
        PortableCapabilitySnapshot::default()
    );
    captures.lock().clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn serialized_capability_refuses_same_domain_before_callback_work() {
    let context = Context::new();
    let capability = { ForeignContextCapability::capture(&context).unwrap() };
    let domain = crate::service::PortableExecutionDomain::serialized();
    capability.bind_portable_execution_domain(domain).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let endpoint_calls = calls.clone();
    let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
        let calls = endpoint_calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(request)
        }
    });
    let owned = capability
        .issue_portable_capability(contract("serialized", 42), endpoint)
        .unwrap();
    let reference = owned.borrow(&capability).unwrap();

    assert!(matches!(
        reference.start(packet()).await,
        Err(PortableCapabilityError::ExecutionDomainReentryUnsupported)
    ));
    assert!(matches!(
        reference.open_stream(1),
        Err(PortableCapabilityError::ExecutionDomainReentryUnsupported)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(matches!(
        owned.release().await,
        Err(PortableCapabilityError::ExecutionDomainReentryUnsupported)
    ));

    context.fiber.dispose().await;
}
}

crate::test_harness::cordis_test! {
async fn stale_serialized_generation_wins_over_reentry_for_start_and_stream() {
    let context = Context::new();
    let capability = ForeignContextCapability::capture(&context).unwrap();
    capability
        .bind_portable_execution_domain(crate::service::PortableExecutionDomain::serialized())
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let endpoint_calls = calls.clone();
    let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
        let calls = endpoint_calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(request)
        }
    });
    let owned = capability
        .issue_portable_capability(contract("stale-serialized", 43), endpoint)
        .unwrap();
    let reference = owned.borrow(&capability).unwrap();

    context.fiber.dispose().await;

    assert!(matches!(
        reference.start(packet()).await,
        Err(PortableCapabilityError::StaleGeneration)
    ));
    assert!(matches!(
        reference.open_stream(1),
        Err(PortableCapabilityError::StaleGeneration)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
}

#[test]
fn envelope_rejects_contract_mismatch_before_callback_work() {
    let context = Context::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let envelope = issued(&context, calls.clone())
        .into_envelope(packet())
        .unwrap();
    let failure = match envelope.take_one(&contract("different", 2)) {
        Ok(_) => panic!("contract mismatch must be refused"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::ContractMismatch
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn envelope_rejects_duplicate_and_missing_owned_claims() {
    let context = Context::new();
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let duplicate = PortableCapabilityOwned {
        occurrence: owned.occurrence.clone(),
        claim: owned.claim,
        owner: owned.owner.clone(),
        owner_generation: owned.owner_generation.clone(),
        owner_token: owned.owner_token,
    };
    let id = owned.occurrence();
    let duplicate_envelope = PortableCapabilityEnvelope {
        value: packet(),
        value_validated: AtomicBool::new(false),
        claims: vec![owned, duplicate],
        claim_ids: std::collections::BTreeSet::from([id]),
    };
    assert!(matches!(
        duplicate_envelope.validate(),
        Err(PortableCapabilityError::DuplicateOwnedClaim)
    ));
    let missing = PortableCapabilityEnvelope {
        value: packet(),
        value_validated: AtomicBool::new(false),
        claims: Vec::new(),
        claim_ids: std::collections::BTreeSet::new(),
    };
    let failure = match missing.take_one(&contract("counter", 1)) {
        Ok(_) => panic!("missing claim must be refused"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::MissingOwnedClaim
    ));
}

crate::test_harness::cordis_test! {
async fn envelope_failures_return_every_move_only_authority_intact() {
    let context = Context::new();
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let duplicate = PortableCapabilityOwned {
        occurrence: owned.occurrence.clone(),
        claim: owned.claim,
        owner: owned.owner.clone(),
        owner_generation: owned.owner_generation.clone(),
        owner_token: owned.owner_token,
    };
    let original_claim = owned.claim;
    let envelope = owned.into_envelope(packet()).unwrap();
    let failure = match envelope.attach_owned(duplicate) {
        Ok(_) => panic!("duplicate authority must be refused"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::DuplicateOwnedClaim
    ));
    let (_, envelope, duplicate) = failure.into_parts();
    assert_eq!(duplicate.claim, original_claim);

    let failure = match envelope.take_all(&[]) {
        Ok(_) => panic!("missing generated contracts must be refused"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::MissingOwnedClaim
    ));
    let (_, envelope) = failure.into_parts();
    let failure = match envelope.take_all(&[contract("different", 2)]) {
        Ok(_) => panic!("contract mismatch must be refused"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::ContractMismatch
    ));
    let (_, envelope) = failure.into_parts();
    let (_, mut claims) = envelope.take_all(&[contract("counter", 1)]).unwrap();
    claims.pop().unwrap().release().await.unwrap();
    drop(duplicate);
    assert_eq!(context.root.capabilities.snapshot(), Default::default());
}
}

crate::test_harness::cordis_test! {
async fn initial_envelope_rotation_refusal_returns_a_releasable_owner() {
    let context = Context::new();
    let mut owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    owned.claim = u64::MAX;
    owned.occurrence.state.lock().owner_claim = u64::MAX;
    let occurrence = owned.occurrence();
    let failure = match owned.into_envelope(packet()) {
        Ok(_) => panic!("exhausted claim rotation must be refused"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::TransferExhausted
    ));
    let (_, recovered) = failure.into_parts();
    assert_eq!(recovered.occurrence(), occurrence);
    recovered.release().await.unwrap();
    assert_eq!(context.root.capabilities.snapshot(), Default::default());
}
}

#[test]
fn envelope_rejects_malformed_unreachable_nodes_before_callback_work() {
    let context = Context::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let malformed = ValuePacket {
        root: 0,
        nodes: vec![
            PortableValueNode::Unit,
            PortableValueNode::Sequence(vec![u32::MAX]),
        ],
    };
    let envelope = issued(&context, calls.clone())
        .into_envelope(malformed)
        .unwrap();
    let failure = match envelope.take_one(&contract("counter", 1)) {
        Ok(_) => panic!("malformed packet must be refused"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::InvalidPacket(_)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn staged_transfer_rejects_contract_mismatch_and_rolls_back_the_same_owner() {
    let context = Context::new();
    let destination = ForeignContextCapability::capture(&context).unwrap();
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let occurrence = owned.occurrence();
    let failure = owned
        .stage_transfer(packet())
        .commit(&destination, &contract("different", 2))
        .unwrap_err();
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::ContractMismatch
    ));
    let (_, restored) = failure.into_parts().1.rollback();
    assert_eq!(restored.occurrence(), occurrence);
    assert!(restored.occurrence.validate_owner(restored.claim).is_ok());
}

#[test]
fn staged_transfer_rejects_the_complete_malformed_graph_before_commit() {
    let context = Context::new();
    let destination = ForeignContextCapability::capture(&context).unwrap();
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let occurrence = owned.occurrence();
    let malformed = ValuePacket {
        root: 0,
        nodes: vec![
            PortableValueNode::Unit,
            PortableValueNode::Sequence(vec![u32::MAX]),
        ],
    };
    let failure = owned
        .stage_transfer(malformed)
        .commit(&destination, &contract("counter", 1))
        .unwrap_err();
    assert!(matches!(
        failure.error(),
        PortableCapabilityError::InvalidPacket(_)
    ));
    let (_, restored) = failure.into_parts().1.rollback();
    assert_eq!(restored.occurrence(), occurrence);
    assert!(restored.occurrence.validate_owner(restored.claim).is_ok());
}

crate::test_harness::cordis_test! {
async fn repeated_operations_and_streams_return_to_exact_child_and_journal_baseline() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("repeated", 3), endpoint)
        .unwrap();
    let borrowed = owned.borrow(&capability).unwrap();
    let (semantic, _) = capability.semantic_context().unwrap();
    let baseline = semantic.fiber.disposables.lock().tokens().len();
    assert_eq!(
        baseline, 2,
        "the resource and its exact owner generation each own one journal token"
    );

    for _ in 0..64 {
        assert_eq!(borrowed.invoke(packet()).await.unwrap(), packet());
        let state = owned.occurrence.state.lock();
        assert!(state.operations.is_empty());
        drop(state);
        assert_eq!(semantic.fiber.disposables.lock().tokens().len(), baseline);
    }

    for _ in 0..64 {
        let (sender, mut receiver) = borrowed.open_stream(1).unwrap();
        sender.send(packet()).await.unwrap();
        assert_eq!(receiver.recv().await.unwrap(), Some(packet()));
        receiver.close().await.unwrap();
        let state = owned.occurrence.state.lock();
        assert!(state.streams.is_empty());
        drop(state);
        assert_eq!(semantic.fiber.disposables.lock().tokens().len(), baseline);
    }
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        PortableCapabilitySnapshot {
            resources: 1,
            ..Default::default()
        }
    );
    owned.release().await.unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    assert!(semantic.fiber.disposables.lock().tokens().is_empty());
}
}

crate::test_harness::cordis_test! {
async fn portable_event_refuses_same_serialized_domain_before_claiming_once_listener() {
    use crate::event::{DispatchError, ListenerOptions, PortableEventContract};

    let root = Context::new();
    let provider = crate::__internal::capture_foreign_context(&root).unwrap();
    provider
        .bind_portable_execution_domain(crate::service::PortableExecutionDomain::serialized())
        .unwrap();
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let consumer = root
        .spawn(PreparedPlugin::from_input(
            CaptureContext(contexts.clone()),
            (),
        ))
        .await
        .unwrap();
    let consumer_capability = bound(&contexts.lock()[0]);
    let event = PortableEventContract::new(
        "test/serialized-event",
        contract("serialized-event-args", 67),
        contract("serialized-event-output", 68),
    )
    .unwrap();
    let _listener = provider
        .enter()
        .unwrap()
        .on_portable_query(
            event.clone(),
            Arc::new(|value| async move { Ok(Some(value)) }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    assert!(matches!(
        provider
            .enter()
            .unwrap()
            .query_portable(event.clone(), crate::Routing::Unscoped, packet())
            .await
            .unwrap(),
        Err(DispatchError::PortableExecutionDomainReentry)
    ));
    assert!(matches!(
        consumer_capability
            .enter()
            .unwrap()
            .query_portable(event.clone(), crate::Routing::Unscoped, packet())
            .await
            .unwrap(),
        Ok(crate::QueryOutcome::Answer(_))
    ));
    assert!(matches!(
        consumer_capability
            .enter()
            .unwrap()
            .query_portable(event, crate::Routing::Unscoped, packet())
            .await
            .unwrap(),
        Ok(crate::QueryOutcome::Miss)
    ));
    consumer.dispose().await.unwrap();
    contexts.lock().clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn portable_event_refuses_a_serialized_cycle_across_two_domains() {
    use crate::event::{DispatchError, ListenerOptions, PortableEventContract};
    use crate::service::PortableExecutionDomain;

    let root = Context::new();
    let caller = crate::__internal::capture_foreign_context(&root).unwrap();
    caller
        .bind_portable_execution_domain(PortableExecutionDomain::serialized())
        .unwrap();
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let peer_fiber = root
        .spawn(PreparedPlugin::from_input(
            CaptureContext(contexts.clone()),
            (),
        ))
        .await
        .unwrap();
    let peer = crate::__internal::capture_foreign_context(&contexts.lock()[0]).unwrap();
    peer.bind_portable_execution_domain(PortableExecutionDomain::serialized())
        .unwrap();
    let forward = PortableEventContract::new(
        "test/serialized-forward",
        contract("forward-args", 69),
        contract("forward-output", 70),
    )
    .unwrap();
    let backward = PortableEventContract::new(
        "test/serialized-backward",
        contract("backward-args", 71),
        contract("backward-output", 72),
    )
    .unwrap();
    let _backward = caller
        .enter()
        .unwrap()
        .on_portable_query(
            backward.clone(),
            Arc::new(|value| async move { Ok(Some(value)) }),
            ListenerOptions::default().once(),
        )
        .unwrap();

    let receiver = peer.clone();
    let back = backward.clone();
    let _forward = peer
        .enter()
        .unwrap()
        .on_portable_query(
            forward.clone(),
            Arc::new(move |value: ValuePacket| {
                let receiver = receiver.clone();
                let back = back.clone();
                async move {
                    assert!(matches!(
                        receiver
                            .enter()
                            .unwrap()
                            .query_portable(back, crate::Routing::Unscoped, value.clone())
                            .await
                            .unwrap(),
                        Err(DispatchError::PortableExecutionDomainReentry)
                    ));
                    Ok(Some(value))
                }
            }),
            ListenerOptions::default(),
        )
        .unwrap();
    assert!(matches!(
        caller
            .enter()
            .unwrap()
            .query_portable(forward, crate::Routing::Unscoped, packet())
            .await
            .unwrap(),
        Ok(crate::QueryOutcome::Answer(_))
    ));
    assert!(matches!(
        peer.enter()
            .unwrap()
            .query_portable(backward, crate::Routing::Unscoped, packet())
            .await
            .unwrap(),
        Ok(crate::QueryOutcome::Answer(_))
    ));
    peer_fiber.dispose().await.unwrap();
    contexts.lock().clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn portable_around_next_cannot_reenter_its_own_serialized_domain() {
    use crate::event::{
        DispatchError, ListenerOptions, PortableAroundFailure, PortableEventContract, PortableNext,
        PortableNextError,
    };
    use crate::service::PortableExecutionDomain;

    let root = Context::new();
    let caller = bound(&root);
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let peer_fiber = root
        .spawn(PreparedPlugin::from_input(
            CaptureContext(contexts.clone()),
            (),
        ))
        .await
        .unwrap();
    let peer = crate::__internal::capture_foreign_context(&contexts.lock()[0]).unwrap();
    peer.bind_portable_execution_domain(PortableExecutionDomain::serialized())
        .unwrap();
    let event = PortableEventContract::new(
        "test/serialized-continuation",
        contract("continuation-args", 73),
        contract("continuation-output", 74),
    )
    .unwrap();
    let _outer = peer
        .enter()
        .unwrap()
        .on_portable_around(
            event.clone(),
            Arc::new(|value, next: PortableNext| async move {
                match next.call(value).await {
                    Err(PortableNextError::Invocation(failure)) => {
                        Err(PortableAroundFailure::Invocation(failure))
                    }
                    other => {
                        panic!("expected a refusal before invoking the next callback: {other:?}")
                    }
                }
            }),
            ListenerOptions::default(),
        )
        .unwrap();
    let inner_calls = Arc::new(AtomicUsize::new(0));
    let calls = inner_calls.clone();
    let _inner = peer
        .enter()
        .unwrap()
        .on_portable_around(
            event.clone(),
            Arc::new(move |value, _next: PortableNext| {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(value))
            }),
            ListenerOptions::default(),
        )
        .unwrap();
    let result = caller
        .enter()
        .unwrap()
        .waterfall_portable(
            event,
            crate::Routing::Unscoped,
            packet(),
            |packet| async move { Ok(packet) },
        )
        .await
        .unwrap();
    let Err(DispatchError::Invocation(failure)) = result else {
        panic!("expected structured continuation refusal");
    };
    assert_eq!(
        failure.portable_failure().unwrap().code,
        "execution-domain-reentry-unsupported"
    );
    assert_eq!(inner_calls.load(Ordering::SeqCst), 0);
    peer_fiber.dispose().await.unwrap();
    contexts.lock().clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn stream_sender_drop_drains_committed_items_then_reports_eof() {
    let root = Context::new();
    let capability = bound(&root);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owner = capability
        .issue_portable_capability(contract("stream-eof", 65), endpoint)
        .unwrap();
    let stream = owner.borrow(&capability).unwrap();
    let (sender, mut receiver) = stream.open_stream(1).unwrap();
    sender.send(packet()).await.unwrap();
    drop(sender);
    assert_eq!(receiver.recv().await.unwrap(), Some(packet()));
    assert_eq!(receiver.recv().await.unwrap(), None);
    receiver.close().await.unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap().streams,
        0
    );
    owner.release().await.unwrap();
}
}

crate::test_harness::cordis_test! {
async fn stream_owner_generation_disposes_the_stream_while_provider_stays_live() {
    let root = Context::new();
    let provider = bound(&root);
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let consumer = root
        .spawn(PreparedPlugin::from_input(
            CaptureContext(contexts.clone()),
            (),
        ))
        .await
        .unwrap();
    let consumer_capability = bound(&contexts.lock()[0]);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owner = provider
        .issue_portable_capability(contract("stream-owner-retirement", 66), endpoint)
        .unwrap();
    let stream = owner.borrow(&consumer_capability).unwrap();
    let (_sender, receiver) = stream.open_stream(0).unwrap();
    consumer.dispose().await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        receiver.completion_receipt().wait(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(provider.portable_capability_snapshot().unwrap().streams, 0);
    owner.release().await.unwrap();
    contexts.lock().clear(); let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send() {
    let root = Context::new();
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let mut fibers = Vec::new();
    for _ in 0..3 {
        let plugin = CaptureContext(contexts.clone());
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, ()))
                .await
                .unwrap(),
        );
    }
    let contexts = std::mem::take(&mut *contexts.lock());
    let provider = bound(&contexts[0]);
    let source = bound(&contexts[1]);
    let destination = bound(&contexts[2]);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = provider
        .issue_portable_capability(contract("stream-move", 31), endpoint)
        .unwrap();
    let borrowed = owned.borrow(&source).unwrap();
    let (sender, mut receiver) = borrowed.open_stream(0).unwrap();

    let admitted = Arc::new(Mutex::new(None));
    let admitted_receiver = Arc::new(Mutex::new(None));
    let service = crate::service::ServiceName::new("cordis.test.stream-carrier");
    let service_contract = PortableContract::new(
        "cordis.test",
        "service",
        "stream-carrier",
        "1.0.0",
        [32; 32],
    )
    .unwrap();
    let _publication = destination
        .provide_portable(
            service.clone(),
            service_contract.clone(),
            Arc::new(StreamCarrierEndpoint {
                admitted: admitted.clone(),
                admitted_receiver: admitted_receiver.clone(),
                reject_sender_once: AtomicBool::new(true),
                reject_receiver_once: AtomicBool::new(true),
            }),
        )
        .unwrap();
    let reference = source.try_portable(&service, &service_contract).unwrap();
    let refused = reference
        .invoke_call(
            PortableCallEnvelope::new(packet()).attach_stream_sender(sender.stage_transfer()),
        )
        .await;
    let failure = match refused {
        Ok(_) => panic!("first call must be refused before Core commit"),
        Err(failure) => failure,
    };
    assert!(matches!(
        failure.error(),
        crate::service::PortableServiceError::Provider(failure)
            if failure.code == "test/refused"
    ));
    let (_, recovery) = failure.into_recovery();
    let recovery = recovery.expect("refused call retains move-only recovery");
    let (_, owners, borrows, mut senders, receivers) = recovery.into_parts();
    assert!(owners.is_empty());
    assert!(borrows.is_empty());
    assert!(receivers.is_empty());
    let sender = senders.remove(0).rollback();
    let result = reference
        .invoke_call(
            PortableCallEnvelope::new(packet()).attach_stream_sender(sender.stage_transfer()),
        )
        .await;
    assert!(result.is_ok());
    let moved = admitted.lock().take().expect("destination owns sender");
    let send = tokio::spawn(async move { moved.send(packet()).await });
    wait_for_senders(&source, 1).await;
    receiver.grant(1).unwrap();
    send.await.unwrap().unwrap();
    assert_eq!(receiver.recv().await.unwrap(), Some(packet()));
    receiver.close().await.unwrap();
    drop(receiver);

    let (source_sender, destination_receiver) = borrowed.open_stream(1).unwrap();
    let refused = reference
        .invoke_call(
            PortableCallEnvelope::new(packet())
                .attach_stream_receiver(destination_receiver.stage_transfer()),
        )
        .await;
    let failure = refused.expect_err("receiver must be refused before Core commit");
    assert!(matches!(
        failure.error(),
        crate::service::PortableServiceError::Provider(failure)
            if failure.code == "test/refused"
    ));
    let (_, recovery) = failure.into_recovery();
    let (_, owners, borrows, senders, mut receivers) = recovery
        .expect("refused receiver retains move-only recovery")
        .into_parts();
    assert!(owners.is_empty());
    assert!(borrows.is_empty());
    assert!(senders.is_empty());
    let mut restored_receiver = receivers.remove(0).rollback();
    let restored_send = tokio::spawn(async move { source_sender.send(packet()).await });
    restored_send.await.unwrap().unwrap();
    assert_eq!(restored_receiver.recv().await.unwrap(), Some(packet()));
    restored_receiver.close().await.unwrap();
    drop(restored_receiver);

    let (source_sender, destination_receiver) = borrowed.open_stream(1).unwrap();
    let result = reference
        .invoke_call(
            PortableCallEnvelope::new(packet())
                .attach_stream_receiver(destination_receiver.stage_transfer()),
        )
        .await;
    assert!(result.is_ok());
    let moved_send = tokio::spawn(async move { source_sender.send(packet()).await });
    moved_send.await.unwrap().unwrap();
    let mut moved_receiver = admitted_receiver
        .lock()
        .take()
        .expect("destination owns receiver");
    assert_eq!(moved_receiver.recv().await.unwrap(), Some(packet()));
    moved_receiver.close().await.unwrap();
    drop(moved_receiver);
    drop(reference);
    drop(borrowed);
    assert_eq!(
        provider.portable_capability_snapshot().unwrap(),
        PortableCapabilitySnapshot {
            resources: 1,
            ..Default::default()
        },
        "every transferred stream task and half joins before provider release"
    );
    owned.release().await.unwrap();
    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await.unwrap();
    }
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}
#[cfg(any())]
#[tokio::test]
async fn stream_half_boundary_stop_marker() {}

crate::test_harness::cordis_test! {
async fn stream_close_and_provider_release_publish_one_terminal_outcome() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("stream-terminal", 33), endpoint)
        .unwrap();
    let borrowed = owned.borrow(&capability).unwrap();
    let cleanup_started = Arc::new(tokio::sync::Notify::new());
    let cleanup_proceed = Arc::new(tokio::sync::Notify::new());
    let cleanup_count = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = borrowed
        .open_stream_with_cleanup(
            0,
            PortableCapabilityCleanup::new({
                let started = cleanup_started.clone();
                let proceed = cleanup_proceed.clone();
                let count = cleanup_count.clone();
                move || async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    proceed.notified().await;
                    Ok::<(), Infallible>(())
                }
            }),
        )
        .unwrap();
    let receipt = receiver.completion_receipt();
    let blocked = tokio::spawn(async move { sender.send(packet()).await });
    let close = tokio::spawn(async move { receiver.close().await });
    cleanup_started.notified().await;
    let release = tokio::spawn(async move { owned.release().await });
    let receipt_waiter = tokio::spawn(receipt.wait());
    tokio::task::yield_now().await;
    assert!(!close.is_finished());
    assert!(!release.is_finished());
    assert!(!receipt_waiter.is_finished());
    assert_eq!(cleanup_count.load(Ordering::SeqCst), 1);
    cleanup_proceed.notify_one();
    close.await.unwrap().unwrap();
    release.await.unwrap().unwrap();
    receipt_waiter.await.unwrap().unwrap();
    assert!(matches!(
        blocked.await.unwrap(),
        Err(PortableCapabilityError::StreamClosed)
    ));
    assert_eq!(cleanup_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn one_stream_releases_exactly_one_of_two_ordered_sends_per_credit() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("stream-one-credit", 34), endpoint)
        .unwrap();
    let borrowed = owned.borrow(&capability).unwrap();
    let (sender, mut receiver) = borrowed.open_stream(0).unwrap();
    let sender = Arc::new(sender);

    let first = tokio::spawn({
        let sender = sender.clone();
        async move { sender.send(text_packet("first")).await }
    });
    wait_for_senders(&capability, 1).await;
    let second = tokio::spawn({
        let sender = sender.clone();
        async move { sender.send(text_packet("second")).await }
    });
    wait_for_senders(&capability, 2).await;

    receiver.grant(1).unwrap();
    first.await.unwrap().unwrap();
    assert!(!second.is_finished());
    assert_eq!(receiver.recv().await.unwrap(), Some(text_packet("first")));
    assert_eq!(
        capability
            .portable_capability_snapshot()
            .unwrap()
            .stream_items,
        0
    );

    receiver.grant(1).unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(receiver.recv().await.unwrap(), Some(text_packet("second")));
    assert_eq!(
        capability
            .portable_capability_snapshot()
            .unwrap()
            .stream_items,
        0
    );

    receiver.close().await.unwrap();
    owned.release().await.unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn new_stream_send_cannot_take_credit_from_an_older_waiter() {
    let context = Context::new();
    let capability = bound(&context);
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let borrowed = owned.borrow(&capability).unwrap();
    let (sender, mut receiver) = borrowed.open_stream(0).unwrap();

    let first = sender.send(text_packet("first"));
    tokio::pin!(first);
    assert!(futures::poll!(&mut first).is_pending());
    receiver.grant(1).unwrap();

    let second = sender.send(text_packet("second"));
    tokio::pin!(second);
    assert!(futures::poll!(&mut second).is_pending());
    first.await.unwrap();
    assert_eq!(receiver.recv().await.unwrap(), Some(text_packet("first")));
    receiver.grant(1).unwrap();
    second.await.unwrap();
    assert_eq!(receiver.recv().await.unwrap(), Some(text_packet("second")));
    receiver.close().await.unwrap();
    owned.release().await.unwrap();
}
}

crate::test_harness::cordis_test! {
async fn cancelling_the_head_stream_waiter_promotes_the_exact_tail_item() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("stream-cancel-head", 35), endpoint)
        .unwrap();
    let borrowed = owned.borrow(&capability).unwrap();
    let (sender, mut receiver) = borrowed.open_stream(0).unwrap();
    let sender = Arc::new(sender);
    let head = tokio::spawn({
        let sender = sender.clone();
        async move { sender.send(text_packet("cancelled-head")).await }
    });
    wait_for_senders(&capability, 1).await;
    let tail = tokio::spawn({
        let sender = sender.clone();
        async move { sender.send(text_packet("surviving-tail")).await }
    });
    wait_for_senders(&capability, 2).await;

    head.abort();
    assert!(head.await.unwrap_err().is_cancelled());
    wait_for_senders(&capability, 1).await;
    receiver.grant(1).unwrap();
    tail.await.unwrap().unwrap();
    assert_eq!(
        receiver.recv().await.unwrap(),
        Some(text_packet("surviving-tail"))
    );
    assert_eq!(
        capability
            .portable_capability_snapshot()
            .unwrap()
            .waiting_senders,
        0
    );
    receiver.close().await.unwrap();
    owned.release().await.unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn exhausted_fresh_waiter_identity_leaves_stream_state_unchanged_and_reuses_a_slot() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("stream-waiter-reuse", 36), endpoint)
        .unwrap();
    let borrowed = owned.borrow(&capability).unwrap();
    let (sender, mut receiver) = borrowed.open_stream(0).unwrap();
    sender.exhaust_waiter_ids(41);
    let sender = Arc::new(sender);
    let occupying = tokio::spawn({
        let sender = sender.clone();
        async move { sender.send(text_packet("occupying")).await }
    });
    wait_for_senders(&capability, 1).await;
    assert!(matches!(
        sender.send(text_packet("refused-input-is-consumed")).await,
        Err(PortableCapabilityError::TransferExhausted)
    ));
    assert_eq!(
        capability
            .portable_capability_snapshot()
            .unwrap()
            .stream_items,
        0
    );

    occupying.abort();
    assert!(occupying.await.unwrap_err().is_cancelled());
    wait_for_senders(&capability, 0).await;
    let retry = tokio::spawn({
        let sender = sender.clone();
        async move { sender.send(text_packet("retry")).await }
    });
    wait_for_senders(&capability, 1).await;
    receiver.grant(1).unwrap();
    retry.await.unwrap().unwrap();
    assert_eq!(receiver.recv().await.unwrap(), Some(text_packet("retry")));
    receiver.close().await.unwrap();
    owned.release().await.unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn release_winning_between_precheck_and_child_admission_refuses_the_child() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("release-race", 4), endpoint)
        .unwrap();
    let mut borrowed = owned.borrow(&capability).unwrap();
    let hook = Arc::new(TestAdmissionHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    borrowed.before_admission = Some(hook.clone());
    let invocation = tokio::spawn(async move { borrowed.invoke(packet()).await });
    hook.reached.notified().await;

    owned.release().await.unwrap();
    hook.proceed.notify_one();
    assert!(matches!(
        invocation.await.unwrap(),
        Err(PortableCapabilityError::StaleOccurrence)
    ));
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
    let (semantic, _) = capability.semantic_context().unwrap();
    let state = semantic.root.capabilities.state.lock();
    assert_eq!(state.operations, 0);
    assert_eq!(state.streams, 0);
    drop(state);
    assert!(semantic.fiber.disposables.lock().tokens().is_empty());
}
}

crate::test_harness::cordis_test! {
async fn stream_bilateral_admission_refusal_retains_typed_zero_contender_terminal() {
    let root = Context::new();
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let mut fibers = Vec::new();
    for _ in 0..2 {
        let plugin = CaptureContext(contexts.clone());
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, ()))
                .await
                .unwrap(),
        );
    }
    let contexts = std::mem::take(&mut *contexts.lock());
    let provider = bound(&contexts[0]);
    let consumer = bound(&contexts[1]);
    let calls = Arc::new(AtomicUsize::new(0));
    let endpoint_calls = calls.clone();
    let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
        let calls = endpoint_calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(request)
        }
    });
    let owned = provider
        .issue_portable_capability(contract("stream-admission-race", 44), endpoint)
        .unwrap();
    let mut borrowed = owned.borrow(&consumer).unwrap();
    let hook = Arc::new(TestStreamAdmissionHook {
        reached: std::sync::Barrier::new(2),
        proceed: std::sync::Barrier::new(2),
        terminal: Mutex::new(None),
    });
    borrowed.before_stream_admission = Some(hook.clone());

    let open = tokio::task::spawn_blocking(move || borrowed.open_stream(1));
    let reached = hook.clone();
    tokio::task::spawn_blocking(move || reached.reached.wait())
        .await
        .unwrap();
    let terminal = hook
        .terminal
        .lock()
        .clone()
        .expect("StreamState and its terminal receipt exist before bilateral admission");

    fibers[1].dispose().await.unwrap();
    let proceed = hook.clone();
    tokio::task::spawn_blocking(move || proceed.proceed.wait())
        .await
        .unwrap();

    assert!(matches!(
        open.await.unwrap(),
        Err(PortableCapabilityError::StaleGeneration)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let receipt = PortableTerminalReceipt {
        terminal: terminal.clone(),
    };
    let outcome = receipt.clone().wait_outcome().await.unwrap();
    assert_eq!(outcome.winner, PortableTerminalClaim::AdmissionRefused);
    assert_eq!(outcome.contenders, 0);
    assert!(terminal.journal_released_for_test());
    assert!(receipt.is_complete());
    assert_eq!(
        root.root.capabilities.snapshot(),
        PortableCapabilitySnapshot {
            resources: 1,
            ..Default::default()
        }
    );

    owned.release().await.unwrap();
    fibers[0].dispose().await.unwrap();
    assert_eq!(root.root.capabilities.snapshot(), Default::default());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn terminal_readiness_observed_after_publication_cannot_lose_wakeup() {
    let terminal = TerminalOccurrence::new();
    terminal.mark_admission_refused();
    terminal.finish_admission(None);
    terminal.install_task(tokio::spawn(async {}));
    terminal.mark_cleaned().await;
    let receipt = PortableTerminalReceipt {
        terminal: Arc::new(terminal),
    };
    tokio::time::timeout(std::time::Duration::from_millis(50), async {
        assert!(receipt.terminal.take_token().await.is_none());
        receipt.terminal.take_task().await.unwrap().await.unwrap();
        receipt.terminal.wait_cleaned().await.unwrap();
        let outcome = receipt.wait_outcome().await.unwrap();
        assert_eq!(outcome.winner, PortableTerminalClaim::AdmissionRefused);
        assert_eq!(outcome.contenders, 0);
    })
    .await
    .expect("published readiness and cleanup state remain observable");
}
}

#[test]
fn terminal_finalizer_claim_has_exactly_one_winner() {
    let terminal = TerminalOccurrence::new();
    assert!(terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
    assert!(!terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
    assert!(!terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
}

crate::test_harness::cordis_test! {
async fn terminal_receipt_freezes_at_barrier_and_ignores_late_contenders() {
    let terminal = Arc::new(TerminalOccurrence::new());
    terminal.finish_admission(None);
    terminal.request_finalizer(PortableTerminalClaim::Completed);
    assert!(terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
    terminal.mark_cleaned_now();
    let receipt = PortableTerminalReceipt {
        terminal: terminal.clone(),
    };
    let first = receipt.clone().wait_outcome().await.unwrap();
    terminal.request_finalizer(PortableTerminalClaim::CallerCancellation);
    assert!(!terminal.claim_finalizer_as(PortableTerminalClaim::CallerCancellation));
    let late = receipt.wait_outcome().await.unwrap();
    assert_eq!(first, late);
    assert_eq!(late.winner, PortableTerminalClaim::Completed);
    assert_eq!(late.contenders, 1);
}
}

crate::test_harness::cordis_test! {
async fn concurrent_terminal_publishers_freeze_one_interleaved_claim_snapshot() {
    let terminal = Arc::new(TerminalOccurrence::new());
    terminal.request_finalizer(PortableTerminalClaim::Completed);
    assert!(terminal.claim_finalizer_as(PortableTerminalClaim::ProviderDisposal));
    let cleanup_published = Arc::new(tokio::sync::Notify::new());
    let publish_again = Arc::new(tokio::sync::Notify::new());
    let cleanup = {
        let terminal = terminal.clone();
        let cleanup_published = cleanup_published.clone();
        let publish_again = publish_again.clone();
        tokio::spawn(async move {
            terminal.publish_outcome(Ok(()));
            cleanup_published.notify_one();
            publish_again.notified().await;
            terminal.try_publish_barrier();
        })
    };
    cleanup_published.notified().await;
    terminal.request_finalizer(PortableTerminalClaim::CallerCancellation);
    let receipt = PortableTerminalReceipt {
        terminal: terminal.clone(),
    };
    let cloned = receipt.clone();
    terminal.mark_journal_released();
    publish_again.notify_one();
    cleanup.await.unwrap();
    let first = receipt.wait_outcome().await.unwrap();
    terminal.request_finalizer(PortableTerminalClaim::ProviderDisposal);
    let late = cloned.wait_outcome().await.unwrap();
    assert_eq!(first, late);
    assert_eq!(first.winner, PortableTerminalClaim::Completed);
    assert_eq!(first.contenders, 2);
    assert_eq!(terminal.finalized_outcome(), Some(first));
}
}

crate::test_harness::cordis_test! {
async fn caller_cancel_and_release_join_the_same_blocked_operation_cleanup() {
    let context = Context::new();
    let capability = bound(&context);
    let started = Arc::new(tokio::sync::Notify::new());
    let endpoint_started = started.clone();
    let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |_| {
        let started = endpoint_started.clone();
        async move {
            started.notify_one();
            std::future::pending().await
        }
    });
    let owned = capability
        .issue_portable_capability(contract("blocked-operation", 5), endpoint)
        .unwrap();
    let occurrence = owned.occurrence.clone();
    let borrowed = owned.borrow(&capability).unwrap();
    let invocation = tokio::spawn(async move { borrowed.invoke(packet()).await });
    started.notified().await;
    let operation = occurrence
        .state
        .lock()
        .operations
        .values()
        .next()
        .unwrap()
        .clone();
    let hook = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    operation
        .terminal
        .before_cleaned
        .lock()
        .replace(hook.clone());
    invocation.abort();
    assert!(invocation.await.unwrap_err().is_cancelled());
    hook.reached.notified().await;
    let release = tokio::spawn(async move { owned.release().await });
    tokio::task::yield_now().await;
    assert!(
        !release.is_finished(),
        "release must join operation cleanup"
    );
    assert_eq!(
        capability.portable_capability_snapshot().unwrap().resources,
        1
    );
    hook.proceed.notify_one();
    release.await.unwrap().unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn stream_close_and_release_join_the_same_blocked_stream_cleanup() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("blocked-stream", 6), endpoint)
        .unwrap();
    let borrowed = owned.borrow(&capability).unwrap();
    let (_sender, receiver) = borrowed.open_stream(1).unwrap();
    let hook = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    receiver
        .terminal_for_test()
        .before_cleaned
        .lock()
        .replace(hook.clone());
    let close = tokio::spawn(async move { receiver.close().await });
    hook.reached.notified().await;
    close.abort();
    assert!(close.await.unwrap_err().is_cancelled());
    let release = tokio::spawn(async move { owned.release().await });
    tokio::task::yield_now().await;
    assert!(!release.is_finished(), "release must join stream cleanup");
    assert_eq!(
        capability.portable_capability_snapshot().unwrap().resources,
        1
    );
    hook.proceed.notify_one();
    release.await.unwrap().unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn explicit_release_and_provider_cleanup_share_one_resource_barrier() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("blocked-resource", 7), endpoint)
        .unwrap();
    let occurrence = owned.occurrence.clone();
    let hook = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    occurrence
        .terminal
        .before_cleaned
        .lock()
        .replace(hook.clone());
    let (semantic, _) = capability.semantic_context().unwrap();
    let token = occurrence.terminal.take_token().await.unwrap();
    let cleanup = semantic.fiber.remove_disposable(token).unwrap();
    let provider_cleanup =
        tokio::spawn(async move { crate::effect::execute_cleanup(cleanup).await.finish().await });
    hook.reached.notified().await;
    let release = tokio::spawn(async move { owned.release().await });
    tokio::task::yield_now().await;
    assert!(!release.is_finished());
    assert!(!provider_cleanup.is_finished());
    assert_eq!(
        capability.portable_capability_snapshot().unwrap().resources,
        1
    );
    hook.proceed.notify_one();
    assert!(matches!(
        release.await.unwrap(),
        Err(PortableCapabilityError::StaleOccurrence)
    ));
    assert!(provider_cleanup.await.unwrap().is_none());
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn release_drops_claimed_owner_cleanup_after_every_commit_guard() {
    struct DropProbe {
        owner: Arc<Fiber>,
        occurrence: Arc<PortableCapabilityOccurrence>,
        unlocked: Arc<AtomicBool>,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            let gate = self.owner.service_mutation_gate.try_lock();
            let journal = self.owner.disposables.try_lock();
            let state = self.occurrence.state.try_lock();
            self.unlocked.store(
                gate.is_some() && journal.is_some() && state.is_some(),
                Ordering::SeqCst,
            );
        }
    }

    let context = Context::new();
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let owner = owned.owner.upgrade().unwrap();
    let unlocked = Arc::new(AtomicBool::new(false));
    let probe = DropProbe {
        owner: owner.clone(),
        occurrence: owned.occurrence.clone(),
        unlocked: unlocked.clone(),
    };
    let replacement = crate::effect::sync_cleanup(move || {
        let _ = &probe;
    });
    let original = match owner.replace_disposable(owned.owner_token, replacement) {
        Ok(cleanup) => cleanup,
        Err(_) => panic!("owner cleanup must remain generation-owned"),
    };
    drop(original);

    owned.release().await.unwrap();
    assert!(
        unlocked.load(Ordering::SeqCst),
        "claimed cleanup destruction must run after gates, journal, and occurrence state unlock"
    );
}
}

crate::test_harness::cordis_test! {
async fn release_losing_final_commit_joins_the_occurrence_terminal_barrier() {
    let context = Context::new();
    let capability = bound(&context);
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let admission = Arc::new(TestAdmissionHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    owned
        .occurrence
        .before_release_admission
        .lock()
        .replace(admission.clone());
    let terminal = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    owned
        .occurrence
        .terminal
        .before_cleaned
        .lock()
        .replace(terminal.clone());

    let release = tokio::spawn(async move { owned.release().await });
    admission.reached.notified().await;
    let close = tokio::spawn(async move { capability.dispose_generation().await });
    terminal.reached.notified().await;
    admission.proceed.notify_one();
    tokio::task::yield_now().await;
    assert!(
        !release.is_finished(),
        "a stale final commit must still join the exact terminal barrier"
    );
    assert!(!close.is_finished());

    terminal.proceed.notify_one();
    close.await.unwrap().unwrap();
    assert!(matches!(
        release.await.unwrap(),
        Err(PortableCapabilityError::StaleOccurrence)
    ));
}
}

crate::test_harness::cordis_test! {
async fn distinct_stale_owner_classification_survives_later_provider_close() {
    let root = Context::new();
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let mut fibers = Vec::new();
    for _ in 0..2 {
        let plugin = CaptureContext(contexts.clone());
        fibers.push(
            root.spawn(PreparedPlugin::from_input(plugin, ()))
                .await
                .unwrap(),
        );
    }
    let contexts = std::mem::take(&mut *contexts.lock());
    let provider = bound(&contexts[0]);
    let destination = bound(&contexts[1]);
    let contract = contract("distinct-stale-owner", 41);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = provider
        .issue_portable_capability(contract.clone(), endpoint)
        .unwrap();
    let (_, owned) = match owned
        .stage_transfer(packet())
        .commit(&destination, &contract)
    {
        Ok(value) => value,
        Err(_) => panic!("destination must accept the exact owner transfer"),
    };
    let classification = Arc::new(TestAdmissionHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    owned
        .occurrence
        .after_release_consumer_inactive
        .lock()
        .replace(classification.clone());
    let before_commit = Arc::new(TestAdmissionHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    owned
        .occurrence
        .before_release_admission
        .lock()
        .replace(before_commit.clone());

    let owner_cleanup = Arc::new(TestAdmissionHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    let owner_cleanup_task = owner_cleanup.clone();
    let _owner_registration = contexts[1]
        .effect(move || {
            let hook = owner_cleanup_task.clone();
            async move {
                hook.reached.notify_one();
                hook.proceed.notified().await;
            }
        })
        .unwrap();
    let provider_cleanup = Arc::new(TestAdmissionHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    let provider_cleanup_task = provider_cleanup.clone();
    let _provider_registration = contexts[0]
        .effect(move || {
            let hook = provider_cleanup_task.clone();
            async move {
                hook.reached.notify_one();
                hook.proceed.notified().await;
            }
        })
        .unwrap();

    let release = tokio::spawn(async move { owned.release().await });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        before_commit.reached.notified(),
    )
    .await
    .expect("release must finish its precheck before owner closure");
    let owner_dispose = tokio::spawn({
        let owner = fibers[1].clone();
        async move { owner.dispose().await }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        owner_cleanup.reached.notified(),
    )
    .await
    .expect("owner disposal must reach the later cleanup");
    before_commit.proceed.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        classification.reached.notified(),
    )
    .await
    .expect("release must observe authoritative ConsumerInactive");
    let provider_dispose = tokio::spawn({
        let provider = fibers[0].clone();
        async move { provider.dispose().await }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        provider_cleanup.reached.notified(),
    )
    .await
    .expect("provider disposal must reach the later cleanup");
    classification.proceed.notify_one();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), release)
            .await
            .expect("stale owner classification must not wait for provider cleanup")
            .unwrap(),
        Err(PortableCapabilityError::StaleOwnerGeneration)
    ));
    assert!(!provider_dispose.is_finished());

    provider_cleanup.proceed.notify_one();
    owner_cleanup.proceed.notify_one();
    provider_dispose.await.unwrap().unwrap();
    owner_dispose.await.unwrap().unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    let _ = root.dispose_fiber_graph_with_outcomes().await;
}
}

crate::test_harness::cordis_test! {
async fn abandoned_call_recovery_releases_every_staged_owner() {
    let context = Context::new();
    let capability = bound(&context);
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let completion = owned.completion_receipt();
    let envelope =
        match PortableCallEnvelope::new(packet()).attach_transfer(owned.stage_transfer(packet())) {
            Ok(envelope) => envelope,
            Err(_) => panic!("unique staged owner must attach"),
        };
    drop(PortableCallRecovery::new(envelope));

    tokio::time::timeout(std::time::Duration::from_secs(5), completion.wait())
        .await
        .expect("dropping refused-call recovery must complete cleanup")
        .unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default(),
        "dropping refused-call recovery must retain drop-means-release semantics"
    );
}
}

crate::test_harness::cordis_test! {
async fn call_recovery_preserves_ordered_transfer_and_borrow_claims() {
    let context = Context::new();
    let first = issued(&context, Arc::new(AtomicUsize::new(0)));
    let second = issued(&context, Arc::new(AtomicUsize::new(0)));
    let borrowed = issued(&context, Arc::new(AtomicUsize::new(0)));
    let expected = [
        first.occurrence(),
        second.occurrence(),
        borrowed.occurrence(),
    ];
    let envelope = PortableCallEnvelope::new(packet());
    let envelope = envelope
        .attach_transfer(first.stage_transfer(packet()))
        .ok()
        .unwrap();
    let envelope = envelope
        .attach_transfer(second.stage_transfer(packet()))
        .ok()
        .unwrap();
    let envelope = envelope
        .attach_borrow(borrowed.stage_borrow())
        .ok()
        .unwrap();

    let (_, transfers, borrows, senders, receivers) =
        PortableCallRecovery::new(envelope).into_parts();
    assert!(senders.is_empty());
    assert!(receivers.is_empty());
    assert_eq!(
        transfers
            .iter()
            .map(|transfer| {
                transfer
                    .owner
                    .as_ref()
                    .expect("recovery transfer retains owner")
                    .occurrence()
            })
            .collect::<Vec<_>>(),
        expected[..2]
    );
    assert_eq!(
        borrows
            .iter()
            .map(|claim| claim.occurrence.id)
            .collect::<Vec<_>>(),
        expected[2..]
    );
    for transfer in transfers {
        let (_, owner) = transfer.rollback();
        owner.release().await.unwrap();
    }
    borrowed.release().await.unwrap();
}
}

crate::test_harness::cordis_test! {
async fn release_winner_survives_caller_cancellation_and_publishes_cleanup() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability(contract("cancelled-release", 8), endpoint)
        .unwrap();
    let receipt = owned.completion_receipt();
    let occurrence = owned.occurrence.clone();
    let hook = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    occurrence
        .terminal
        .before_cleaned
        .lock()
        .replace(hook.clone());
    let release = tokio::spawn(async move { owned.release().await });
    hook.reached.notified().await;
    release.abort();
    assert!(release.await.unwrap_err().is_cancelled());
    let waiter = tokio::spawn(async move { occurrence.close().await });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    assert_eq!(
        capability.portable_capability_snapshot().unwrap().resources,
        1
    );
    hook.proceed.notify_one();
    waiter.await.unwrap();
    receipt.wait().await.unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn successful_operation_cleanup_survives_invoker_cancellation() {
    let context = Context::new();
    let capability = bound(&context);
    let entered = Arc::new(tokio::sync::Notify::new());
    let proceed = Arc::new(tokio::sync::Notify::new());
    let endpoint_entered = entered.clone();
    let endpoint_proceed = proceed.clone();
    let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
        let entered = endpoint_entered.clone();
        let proceed = endpoint_proceed.clone();
        async move {
            entered.notify_one();
            proceed.notified().await;
            Ok(request)
        }
    });
    let owned = capability
        .issue_portable_capability(contract("completed-operation", 9), endpoint)
        .unwrap();
    let occurrence = owned.occurrence.clone();
    let borrowed = owned.borrow(&capability).unwrap();
    let invocation = tokio::spawn(async move { borrowed.invoke(packet()).await });
    entered.notified().await;
    let operation = occurrence
        .state
        .lock()
        .operations
        .values()
        .next()
        .unwrap()
        .clone();
    let hook = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    operation
        .terminal
        .before_cleaned
        .lock()
        .replace(hook.clone());
    proceed.notify_one();
    hook.reached.notified().await;
    invocation.abort();
    assert!(invocation.await.unwrap_err().is_cancelled());
    let release = tokio::spawn(async move { owned.release().await });
    tokio::task::yield_now().await;
    assert!(!release.is_finished());
    assert_eq!(
        capability
            .portable_capability_snapshot()
            .unwrap()
            .operations,
        1
    );
    hook.proceed.notify_one();
    release.await.unwrap().unwrap();
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn terminal_receipt_waits_for_cleanup_and_journal_replacement_release() {
    let context = Context::new();
    let capability = bound(&context);
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let borrowed = owned.borrow(&capability).unwrap();
    let started = borrowed.start(packet()).await.unwrap();
    let receipt = started.completion_receipt();
    let operation = owned
        .occurrence
        .state
        .lock()
        .operations
        .values()
        .next()
        .unwrap()
        .clone();
    let hook = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    operation
        .terminal
        .before_journal_released
        .lock()
        .replace(hook.clone());
    drop(started);
    hook.reached.notified().await;
    assert!(operation.terminal.cleanup_published_for_test());
    assert!(!operation.terminal.journal_released_for_test());
    let tracked_pending_child = owned.occurrence.state.lock().operations.len() == 1;
    let receipt_waiter = tokio::spawn(receipt.wait());
    tokio::task::yield_now().await;
    assert!(!receipt_waiter.is_finished());
    let release = tokio::spawn(async move { owned.release().await });
    tokio::task::yield_now().await;
    let release_pending = !release.is_finished();
    hook.proceed.notify_one();
    receipt_waiter.await.unwrap().unwrap();
    release.await.unwrap().unwrap();
    assert!(
        tracked_pending_child,
        "parent must retain the child while its journal obligation is live"
    );
    assert!(
        release_pending,
        "parent release must join the child barrier"
    );
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}

crate::test_harness::cordis_test! {
async fn receipt_waits_until_provider_owned_cleanup_returns_to_its_drain() {
    let context = Context::new();
    let capability = bound(&context);
    let provider_control = capability.clone();
    let owned = issued(&context, Arc::new(AtomicUsize::new(0)));
    let ledger = owned.occurrence.ledger.upgrade().unwrap();
    let borrowed = owned.borrow(&capability).unwrap();
    let started = borrowed.start(packet()).await.unwrap();
    let receipt = started.completion_receipt();
    let operation = owned
        .occurrence
        .state
        .lock()
        .operations
        .values()
        .next()
        .unwrap()
        .clone();
    let hook = Arc::new(crate::effect::EffectTestCompletionHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    operation
        .terminal
        .install_provider_completion_hook(hook.clone());
    let provider_cleanup = tokio::spawn(async move { provider_control.dispose_generation().await });
    hook.reached.notified().await;
    assert!(operation.terminal.cleanup_published_for_test());
    assert!(!operation.terminal.journal_released_for_test());
    drop(started);
    let receipt_waiter = tokio::spawn(receipt.wait());
    tokio::task::yield_now().await;
    assert!(!receipt_waiter.is_finished());
    assert!(!provider_cleanup.is_finished());
    hook.proceed.notify_one();
    provider_cleanup.await.unwrap().unwrap();
    receipt_waiter.await.unwrap().unwrap();
    drop(owned);
    assert_eq!(ledger.snapshot(), Default::default());
}
}

crate::test_harness::cordis_test! {
async fn resource_cleanup_error_publishes_once_and_unblocks_every_waiter() {
    let context = Context::new();
    let capability = bound(&context);
    let endpoint: Arc<dyn PortableCapabilityEndpoint> =
        Arc::new(|request| async move { Ok(request) });
    let owned = capability
        .issue_portable_capability_with_cleanup(
            contract("resource-error", 10),
            endpoint.clone(),
            PortableCapabilityCleanup::new(|| async {
                Err::<(), _>(std::io::Error::other("resource cleanup refused"))
            }),
        )
        .unwrap();
    let occurrence = owned.occurrence.clone();
    let hook = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    occurrence
        .terminal
        .before_cleaned
        .lock()
        .replace(hook.clone());
    let release = tokio::spawn(async move { owned.release().await });
    hook.reached.notified().await;
    let competing = {
        let occurrence = occurrence.clone();
        tokio::spawn(async move { occurrence.close().await })
    };
    let outcome_waiter = {
        let terminal = occurrence.terminal.clone();
        tokio::spawn(async move { terminal.wait_cleaned().await })
    };
    tokio::task::yield_now().await;
    assert!(!release.is_finished());
    assert!(!competing.is_finished());
    hook.proceed.notify_one();
    let failure = match release.await.unwrap() {
        Err(PortableCapabilityError::Cleanup { failure }) => failure,
        other => panic!("unexpected resource cleanup result: {other:?}"),
    };
    assert_eq!(
        failure.kind(),
        crate::effect::EffectFailureKind::ReturnedError
    );
    assert_eq!(failure.diagnostic(), "resource cleanup refused");
    let waiter_failure = outcome_waiter.await.unwrap().unwrap_err();
    assert!(Arc::ptr_eq(&failure, &waiter_failure));
    competing.await.unwrap();
    assert_eq!(
        occurrence.terminal.failure_reports.load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );

    let healthy = capability
        .issue_portable_capability(contract("healthy-peer", 11), endpoint)
        .unwrap();
    assert_eq!(
        healthy
            .borrow(&capability)
            .unwrap()
            .invoke(packet())
            .await
            .unwrap(),
        packet()
    );
    healthy.release().await.unwrap();
}
}

crate::test_harness::cordis_test! {
async fn child_cleanup_panic_publishes_once_and_provider_waiter_finishes() {
    let context = Context::new();
    let capability = bound(&context);
    let entered = Arc::new(tokio::sync::Notify::new());
    let proceed = Arc::new(tokio::sync::Notify::new());
    let endpoint_entered = entered.clone();
    let endpoint_proceed = proceed.clone();
    let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(move |request| {
        let entered = endpoint_entered.clone();
        let proceed = endpoint_proceed.clone();
        async move {
            entered.notify_one();
            proceed.notified().await;
            Ok(request)
        }
    });
    let owned = capability
        .issue_portable_capability(contract("child-panic", 12), endpoint)
        .unwrap();
    let occurrence = owned.occurrence.clone();
    let borrowed = owned.borrow(&capability).unwrap();
    let invocation = tokio::spawn(async move {
        borrowed
            .invoke_with_cleanup(
                packet(),
                PortableCapabilityCleanup::new(|| async {
                    panic!("child cleanup panic");
                    #[allow(unreachable_code)]
                    Ok::<(), std::io::Error>(())
                }),
            )
            .await
    });
    entered.notified().await;
    let operation = occurrence
        .state
        .lock()
        .operations
        .values()
        .next()
        .unwrap()
        .clone();
    let hook = Arc::new(TestTerminalHook {
        reached: tokio::sync::Notify::new(),
        proceed: tokio::sync::Notify::new(),
    });
    operation
        .terminal
        .before_cleaned
        .lock()
        .replace(hook.clone());
    proceed.notify_one();
    hook.reached.notified().await;
    let release = tokio::spawn(async move { owned.release().await });
    // Closing takes the child work set under this same lock. Wait for
    // that claim before allowing the failed child to retire itself.
    while occurrence.state.lock().open {
        tokio::task::yield_now().await;
    }
    assert!(!invocation.is_finished());
    assert!(!release.is_finished());
    hook.proceed.notify_one();
    let failure = match invocation.await.unwrap() {
        Err(PortableCapabilityError::Cleanup { failure }) => failure,
        other => panic!("unexpected child cleanup result: {other:?}"),
    };
    assert_eq!(failure.kind(), crate::effect::EffectFailureKind::Panic);
    assert_eq!(failure.diagnostic(), "child cleanup panic");
    let release_failure = match release.await.unwrap() {
        Err(PortableCapabilityError::Cleanup { failure }) => failure,
        other => panic!("unexpected propagated child cleanup result: {other:?}"),
    };
    assert!(Arc::ptr_eq(&failure, &release_failure));
    assert_eq!(
        operation.terminal.failure_reports.load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        occurrence.terminal.failure_reports.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        capability.portable_capability_snapshot().unwrap(),
        Default::default()
    );
}
}
