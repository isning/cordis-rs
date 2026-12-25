//! Forward and invariant tests for C3 flat `PortableWireFrame` and abortable
//! inline `CallSlot`.

#![cfg(all(feature = "internal-api", feature = "experimental-foreign"))]

use cordis_core::__internal::{
    PortableExecutionDomain, PortableFrameFuture, PortableWireFrame, capture_foreign_context,
};
use cordis_core::event::WireBytes;
use cordis_core::service::{
    PortableContract, PortableServiceEndpoint, PortableServiceError, PortableServiceFailure,
    PortableServiceFuture, PortableServiceRef, ServiceName, ValuePacket,
};
use cordis_core::{Context, FiberHandle, Plugin, PreparedPlugin};
use std::borrow::Cow;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::task::{Context as TaskContext, Poll};
use std::thread::ThreadId;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);

fn test_contract(name: &str) -> PortableContract {
    PortableContract::new("cordis.test", "c3", name, "1.0.0", [0xC3; 32]).unwrap()
}

fn empty_frame(method: &'static str, codec: u8, bytes: &[u8]) -> PortableWireFrame {
    PortableWireFrame {
        method: Cow::Borrowed(method),
        codec,
        payload: WireBytes::Shared(Arc::from(bytes)),
        transfer_count: 0,
    }
}

struct ProviderPlugin {
    service_name: ServiceName,
    contract: PortableContract,
    domain: PortableExecutionDomain,
    endpoint: Arc<dyn PortableServiceEndpoint>,
}

impl Plugin for ProviderPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let foreign = capture_foreign_context(&ctx).unwrap();
        assert!(foreign.bind_portable_execution_domain(self.domain.clone()));
        let _pub = foreign
            .provide_portable(
                self.service_name.clone(),
                self.contract.clone(),
                self.endpoint.clone(),
            )
            .unwrap();
        Ok(())
    }
}

async fn spawn_provider(
    root: &Context,
    service_name: &str,
    contract: &PortableContract,
    domain: PortableExecutionDomain,
    endpoint: Arc<dyn PortableServiceEndpoint>,
) -> FiberHandle {
    root.spawn(PreparedPlugin::from_input(
        ProviderPlugin {
            service_name: ServiceName::new(service_name),
            contract: contract.clone(),
            domain,
            endpoint,
        },
        (),
    ))
    .await
    .unwrap()
}

fn resolve_ref(
    root: &Context,
    service_name: &str,
    contract: &PortableContract,
    consumer_domain: PortableExecutionDomain,
) -> PortableServiceRef {
    let foreign = capture_foreign_context(root).unwrap();
    let _ = foreign.bind_portable_execution_domain(consumer_domain);
    foreign
        .try_portable(&ServiceName::new(service_name), contract)
        .unwrap()
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Pure-value `invoke_frame` (`transfer_count == 0`) runs inline on the caller
/// thread without `tokio::spawn` and preserves zero-copy `WireBytes` payloads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_wire_frame_completes_zero_spawn_on_caller_thread() {
    struct EchoEndpoint {
        observed_thread: Arc<parking_lot::Mutex<Option<ThreadId>>>,
    }

    impl PortableServiceEndpoint for EchoEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!("wire frame path must bypass ValuePacket")
        }

        fn invoke_frame(&self, frame: PortableWireFrame) -> PortableFrameFuture {
            let observed = self.observed_thread.clone();
            Box::pin(async move {
                *observed.lock() = Some(std::thread::current().id());
                Ok(PortableWireFrame {
                    method: Cow::Owned(format!("reply:{}", frame.method)),
                    codec: frame.codec,
                    payload: frame.payload,
                    transfer_count: 0,
                })
            })
        }
    }

    struct OwnedBuf(Vec<u8>);
    impl AsRef<[u8]> for OwnedBuf {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }

    let root = Context::new();
    let contract = test_contract("echo");
    let observed_thread = Arc::new(parking_lot::Mutex::new(None));
    let _provider = spawn_provider(
        &root,
        "c3.echo",
        &contract,
        PortableExecutionDomain::reentrant(),
        Arc::new(EchoEndpoint {
            observed_thread: observed_thread.clone(),
        }),
    )
    .await;

    let svc = resolve_ref(
        &root,
        "c3.echo",
        &contract,
        PortableExecutionDomain::reentrant(),
    );

    // Poll synchronously on this thread using `futures::poll!` so a spawned
    // task could never run on this exact ThreadId within the same poll call.
    let caller_tid = std::thread::current().id();
    let mut fut = Box::pin(svc.invoke_frame(PortableWireFrame {
        method: Cow::Borrowed("ping"),
        codec: 0b0100,
        payload: WireBytes::Owned(Arc::new(OwnedBuf(b"zero-copy".to_vec()))),
        transfer_count: 0,
    }));
    let Poll::Ready(Ok(reply)) = futures::poll!(fut.as_mut()) else {
        panic!("ready inline wire-frame future must resolve on first poll without spawning");
    };
    assert_eq!(*observed_thread.lock(), Some(caller_tid));
    assert_eq!(reply.method.as_ref(), "reply:ping");
    assert_eq!(reply.codec, 0b0100);
    assert_eq!(reply.payload.as_slice(), b"zero-copy");
}

/// `CallSlot::Polling` initialized before `push_gated_portable_call` blocks
/// concurrent provider `dispose()` until `invoke_frame` finishes and `fut::drop`
/// completes, then caller observes `StaleOccurrence` strictly after cleanup.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pre_admission_polling_barrier_blocks_concurrent_dispose_until_fut_drop() {
    struct BlockingInvokeEndpoint {
        entered_invoke: Arc<Barrier>,
        release_invoke: Arc<Barrier>,
        fut_dropped: Arc<AtomicBool>,
    }

    impl PortableServiceEndpoint for BlockingInvokeEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
            self.entered_invoke.wait();
            self.release_invoke.wait();
            let guard = DropFlag(self.fut_dropped.clone());
            Box::pin(async move {
                let _guard = guard;
                std::future::pending().await
            })
        }
    }

    let root = Context::new();
    let contract = test_contract("pre_admission");
    let entered_invoke = Arc::new(Barrier::new(2));
    let release_invoke = Arc::new(Barrier::new(2));
    let fut_dropped = Arc::new(AtomicBool::new(false));

    let provider = spawn_provider(
        &root,
        "c3.pre-admission",
        &contract,
        PortableExecutionDomain::reentrant(),
        Arc::new(BlockingInvokeEndpoint {
            entered_invoke: entered_invoke.clone(),
            release_invoke: release_invoke.clone(),
            fut_dropped: fut_dropped.clone(),
        }),
    )
    .await;

    let svc = resolve_ref(
        &root,
        "c3.pre-admission",
        &contract,
        PortableExecutionDomain::reentrant(),
    );

    let call_task = tokio::task::spawn_blocking(move || svc.invoke_frame(empty_frame("m", 1, &[])));

    // Wait until `endpoint.invoke_frame` is actively running (slot is `Polling`).
    let entered = entered_invoke.clone();
    tokio::task::spawn_blocking(move || entered.wait())
        .await
        .unwrap();

    // Start provider dispose while `invoke_frame` is blocked inside `Polling`.
    let dispose_task = tokio::spawn(async move { provider.dispose().await });

    // `dispose()` must NOT finish while `invoke_frame` is still running.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !dispose_task.is_finished(),
        "provider dispose must block on CallSlot::Polling until invoke_frame completes"
    );

    // Release `invoke_frame`; it must see `Aborted`, drop `fut`, then wake `dispose()`.
    let release = release_invoke.clone();
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .unwrap();

    let dispose_res = tokio::time::timeout(TIMEOUT, dispose_task)
        .await
        .expect("dispose must complete after invoke_frame releases")
        .unwrap();
    assert!(dispose_res.is_ok());
    assert!(
        fut_dropped.load(Ordering::SeqCst),
        "fut::drop must complete strictly before provider dispose returns"
    );

    let call_fut = call_task.await.unwrap();
    let call_res = tokio::time::timeout(TIMEOUT, call_fut)
        .await
        .expect("caller must resolve to StaleOccurrence");
    assert!(matches!(
        call_res,
        Err(PortableServiceError::StaleOccurrence { .. })
    ));
}

/// When caller is parked in `CallSlot::Idle`, provider `dispose()` drops `fut`
/// inside `catch_unwind` and wakes the parked caller cleanly to `StaleOccurrence`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_in_idle_drops_fut_and_wakes_parked_caller() {
    struct PendingEndpoint {
        polled: Arc<tokio::sync::Notify>,
        fut_dropped: Arc<AtomicBool>,
    }

    impl PortableServiceEndpoint for PendingEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
            let polled = self.polled.clone();
            let guard = DropFlag(self.fut_dropped.clone());
            Box::pin(async move {
                let _guard = guard;
                polled.notify_one();
                std::future::pending().await
            })
        }
    }

    let root = Context::new();
    let contract = test_contract("idle_wake");
    let polled = Arc::new(tokio::sync::Notify::new());
    let fut_dropped = Arc::new(AtomicBool::new(false));

    let provider = spawn_provider(
        &root,
        "c3.idle-wake",
        &contract,
        PortableExecutionDomain::reentrant(),
        Arc::new(PendingEndpoint {
            polled: polled.clone(),
            fut_dropped: fut_dropped.clone(),
        }),
    )
    .await;

    let svc = resolve_ref(
        &root,
        "c3.idle-wake",
        &contract,
        PortableExecutionDomain::reentrant(),
    );

    let call_task = tokio::spawn(async move { svc.invoke_frame(empty_frame("wait", 1, &[])).await });
    tokio::time::timeout(TIMEOUT, polled.notified())
        .await
        .expect("provider future must be polled at least once");

    // Yield briefly so caller parks in `CallSlot::Idle { fut, waker: Some(..) }`.
    tokio::task::yield_now().await;

    tokio::time::timeout(TIMEOUT, provider.dispose())
        .await
        .expect("dispose must not deadlock")
        .unwrap();
    assert!(
        fut_dropped.load(Ordering::SeqCst),
        "dispose in Idle must drop fut before returning"
    );

    let res = tokio::time::timeout(TIMEOUT, call_task)
        .await
        .expect("parked caller must be woken by dispose")
        .unwrap();
    assert!(matches!(
        res,
        Err(PortableServiceError::StaleOccurrence { .. })
    ));
}

/// Moving `PortableWait` inside `fut` ensures provider `dispose()` releases the
/// wait-graph edge even if the caller holds `InlineCallFuture` completely unpolled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_releases_portable_wait_even_when_caller_holds_future_unpolled() {
    struct NeverReadyEndpoint {
        fut_dropped: Arc<AtomicBool>,
    }

    impl PortableServiceEndpoint for NeverReadyEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
            let guard = DropFlag(self.fut_dropped.clone());
            Box::pin(async move {
                let _guard = guard;
                std::future::pending().await
            })
        }
    }

    struct ReadyEndpoint;
    impl PortableServiceEndpoint for ReadyEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, frame: PortableWireFrame) -> PortableFrameFuture {
            Box::pin(async move { Ok(frame) })
        }
    }

    let root = Context::new();
    let contract_a = test_contract("wait_a");
    let contract_b = test_contract("wait_b");

    // Serialized consumer domain A -> Reentrant provider domain B.
    let domain_a = PortableExecutionDomain::serialized();
    let domain_b = PortableExecutionDomain::reentrant();

    let fut_dropped = Arc::new(AtomicBool::new(false));
    let provider_b = spawn_provider(
        &root,
        "c3.provider-b",
        &contract_a,
        domain_b.clone(),
        Arc::new(NeverReadyEndpoint {
            fut_dropped: fut_dropped.clone(),
        }),
    )
    .await;

    // Second provider on domain A so B -> A tests cycle detection against A -> B.
    let _provider_a = spawn_provider(
        &root,
        "c3.provider-a",
        &contract_b,
        domain_a.clone(),
        Arc::new(ReadyEndpoint),
    )
    .await;

    let svc_b = resolve_ref(&root, "c3.provider-b", &contract_a, domain_a.clone());

    // Create `InlineCallFuture` and hold it COMPLETELY UNPOLLED.
    let _held_unpolled = svc_b.invoke_frame(empty_frame("hold", 1, &[]));

    // While `_held_unpolled` is alive, edge A -> B is active in the wait graph,
    // so a call from domain B -> serialized domain A must fail cycle detection.
    struct CycleProbePlugin {
        contract: PortableContract,
        domain_b: PortableExecutionDomain,
        reentry_rejected: Arc<AtomicBool>,
        succeeded_after_dispose: Arc<AtomicBool>,
        check_after_dispose: Arc<tokio::sync::Notify>,
        done_after_dispose: Arc<tokio::sync::Notify>,
    }

    impl Plugin for CycleProbePlugin {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
            let foreign = capture_foreign_context(&ctx).unwrap();
            assert!(foreign.bind_portable_execution_domain(self.domain_b.clone()));
            let svc_a = foreign
                .try_portable(&ServiceName::new("c3.provider-a"), &self.contract)
                .unwrap();

            // Cycle A -> B -> A must be rejected while `_held_unpolled` holds A -> B.
            let res = svc_a.invoke_frame(empty_frame("cycle", 1, &[])).await;
            if matches!(
                res,
                Err(PortableServiceError::ExecutionDomainReentryUnsupported { .. })
            ) {
                self.reentry_rejected.store(true, Ordering::SeqCst);
            }

            let check = self.check_after_dispose.clone();
            let done = self.done_after_dispose.clone();
            let succeeded = self.succeeded_after_dispose.clone();
            tokio::spawn(async move {
                check.notified().await;
                let res = svc_a.invoke_frame(empty_frame("after-dispose", 1, &[])).await;
                if res.is_ok() {
                    succeeded.store(true, Ordering::SeqCst);
                }
                done.notify_one();
            });
            Ok(())
        }
    }

    let reentry_rejected = Arc::new(AtomicBool::new(false));
    let succeeded_after_dispose = Arc::new(AtomicBool::new(false));
    let check_after_dispose = Arc::new(tokio::sync::Notify::new());
    let done_after_dispose = Arc::new(tokio::sync::Notify::new());

    let _probe = root
        .spawn(PreparedPlugin::from_input(
            CycleProbePlugin {
                contract: contract_b.clone(),
                domain_b: domain_b.clone(),
                reentry_rejected: reentry_rejected.clone(),
                succeeded_after_dispose: succeeded_after_dispose.clone(),
                check_after_dispose: check_after_dispose.clone(),
                done_after_dispose: done_after_dispose.clone(),
            },
            (),
        ))
        .await
        .unwrap();

    assert!(
        reentry_rejected.load(Ordering::SeqCst),
        "A -> B wait edge must be active while InlineCallFuture is held unpolled"
    );

    // Dispose provider B while `_held_unpolled` is STILL alive and unpolled!
    tokio::time::timeout(TIMEOUT, provider_b.dispose())
        .await
        .expect("dispose must succeed while caller holds future unpolled")
        .unwrap();
    assert!(fut_dropped.load(Ordering::SeqCst));

    // Edge A -> B must now be released even though `_held_unpolled` is still alive.
    check_after_dispose.notify_one();
    tokio::time::timeout(TIMEOUT, done_after_dispose.notified())
        .await
        .expect("post-dispose call must complete");
    assert!(
        succeeded_after_dispose.load(Ordering::SeqCst),
        "PortableWait edge must be released by dispose() even while InlineCallFuture is held unpolled"
    );

    // Keep `_held_unpolled` alive until after the assertion, then verify it
    // resolves cleanly to `StaleOccurrence`.
    let res = tokio::time::timeout(TIMEOUT, _held_unpolled)
        .await
        .unwrap();
    assert!(matches!(
        res,
        Err(PortableServiceError::StaleOccurrence { .. })
    ));
}

/// When provider `dispose()` races with an active `fut.poll(cx)` (`CallSlot::Polling`),
/// `fut::drop` MUST complete strictly before `dispose()` finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fut_drop_completes_strictly_before_racing_dispose_returns() {
    struct BlockingPollFuture {
        entered_poll: Arc<Barrier>,
        release_poll: Arc<Barrier>,
        fut_dropped: Arc<AtomicBool>,
        drop_delay: Duration,
    }

    impl Future for BlockingPollFuture {
        type Output = Result<PortableWireFrame, PortableServiceFailure>;

        fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
            self.entered_poll.wait();
            self.release_poll.wait();
            Poll::Pending
        }
    }

    impl Drop for BlockingPollFuture {
        fn drop(&mut self) {
            std::thread::sleep(self.drop_delay);
            self.fut_dropped.store(true, Ordering::SeqCst);
        }
    }

    struct BlockingPollEndpoint {
        entered_poll: Arc<Barrier>,
        release_poll: Arc<Barrier>,
        fut_dropped: Arc<AtomicBool>,
    }

    impl PortableServiceEndpoint for BlockingPollEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
            Box::pin(BlockingPollFuture {
                entered_poll: self.entered_poll.clone(),
                release_poll: self.release_poll.clone(),
                fut_dropped: self.fut_dropped.clone(),
                drop_delay: Duration::from_millis(40),
            })
        }
    }

    let root = Context::new();
    let contract = test_contract("racing_poll");
    let entered_poll = Arc::new(Barrier::new(2));
    let release_poll = Arc::new(Barrier::new(2));
    let fut_dropped = Arc::new(AtomicBool::new(false));

    let provider = spawn_provider(
        &root,
        "c3.racing-poll",
        &contract,
        PortableExecutionDomain::reentrant(),
        Arc::new(BlockingPollEndpoint {
            entered_poll: entered_poll.clone(),
            release_poll: release_poll.clone(),
            fut_dropped: fut_dropped.clone(),
        }),
    )
    .await;

    let svc = resolve_ref(
        &root,
        "c3.racing-poll",
        &contract,
        PortableExecutionDomain::reentrant(),
    );

    let call_task = tokio::spawn(async move { svc.invoke_frame(empty_frame("race", 1, &[])).await });

    // Wait until caller is inside `fut.poll(cx)` (`CallSlot::Polling`).
    let entered = entered_poll.clone();
    tokio::task::spawn_blocking(move || entered.wait())
        .await
        .unwrap();

    // Start provider dispose; it sees `Polling`, marks `Aborted`, awaits `poll_finished`.
    let dispose_task = tokio::spawn(async move { provider.dispose().await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !dispose_task.is_finished(),
        "dispose must block while fut.poll is active"
    );

    // Release `fut.poll`; caller must drop `fut` (taking 40ms) BEFORE signaling `poll_finished`.
    let release = release_poll.clone();
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .unwrap();

    tokio::time::timeout(TIMEOUT, dispose_task)
        .await
        .expect("dispose must complete after fut::drop")
        .unwrap()
        .unwrap();
    assert!(
        fut_dropped.load(Ordering::SeqCst),
        "fut::drop must have completed strictly before dispose() returned"
    );

    let call_res = tokio::time::timeout(TIMEOUT, call_task)
        .await
        .expect("caller must resolve")
        .unwrap();
    assert!(matches!(
        call_res,
        Err(PortableServiceError::StaleOccurrence { .. })
    ));
}

/// Both synchronous panics in `invoke_frame` and async panics in `fut.poll` are
/// contained into `PortableServiceError::ProviderPanicked` without unwinding.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_panics_in_invoke_frame_and_poll_are_contained() {
    struct SyncPanicEndpoint;
    impl PortableServiceEndpoint for SyncPanicEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
            panic!("sync invoke_frame boom")
        }
    }

    struct AsyncPanicEndpoint;
    impl PortableServiceEndpoint for AsyncPanicEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, _frame: PortableWireFrame) -> PortableFrameFuture {
            Box::pin(async move {
                panic!("async poll boom");
            })
        }
    }

    let root = Context::new();
    let c_sync = test_contract("panic_sync");
    let c_async = test_contract("panic_async");

    let p_sync = spawn_provider(
        &root,
        "c3.panic-sync",
        &c_sync,
        PortableExecutionDomain::reentrant(),
        Arc::new(SyncPanicEndpoint),
    )
    .await;
    let p_async = spawn_provider(
        &root,
        "c3.panic-async",
        &c_async,
        PortableExecutionDomain::reentrant(),
        Arc::new(AsyncPanicEndpoint),
    )
    .await;

    let svc_sync = resolve_ref(
        &root,
        "c3.panic-sync",
        &c_sync,
        PortableExecutionDomain::reentrant(),
    );
    let svc_async = resolve_ref(
        &root,
        "c3.panic-async",
        &c_async,
        PortableExecutionDomain::reentrant(),
    );

    match svc_sync.invoke_frame(empty_frame("boom", 1, &[])).await {
        Err(PortableServiceError::ProviderPanicked { diagnostic }) => {
            assert_eq!(diagnostic, "sync invoke_frame boom");
        }
        other => panic!("expected ProviderPanicked, got {other:?}"),
    }

    match svc_async.invoke_frame(empty_frame("boom", 1, &[])).await {
        Err(PortableServiceError::ProviderPanicked { diagnostic }) => {
            assert_eq!(diagnostic, "async poll boom");
        }
        other => panic!("expected ProviderPanicked, got {other:?}"),
    }

    // Both providers must dispose cleanly with no leaked disposables.
    tokio::time::timeout(TIMEOUT, p_sync.dispose())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TIMEOUT, p_async.dispose())
        .await
        .unwrap()
        .unwrap();
}

/// Caller early `Drop` MUST NOT drop an admitted provider future inline;
/// instead it detaches onto Cordis's completion runtime so the provider future
/// finishes naturally when its gate opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_early_drop_detaches_admitted_future_without_inline_drop() {
    struct GatedEndpoint {
        gate: Arc<tokio::sync::Notify>,
        completed: Arc<tokio::sync::Notify>,
        completed_count: Arc<AtomicUsize>,
        dropped_early: Arc<AtomicBool>,
    }

    impl PortableServiceEndpoint for GatedEndpoint {
        fn invoke(&self, _request: ValuePacket) -> PortableServiceFuture {
            unreachable!()
        }

        fn invoke_frame(&self, frame: PortableWireFrame) -> PortableFrameFuture {
            let gate = self.gate.clone();
            let completed = self.completed.clone();
            let completed_count = self.completed_count.clone();
            let dropped_early = self.dropped_early.clone();
            Box::pin(async move {
                struct EarlyDropDetector {
                    finished: bool,
                    flag: Arc<AtomicBool>,
                }
                impl Drop for EarlyDropDetector {
                    fn drop(&mut self) {
                        if !self.finished {
                            self.flag.store(true, Ordering::SeqCst);
                        }
                    }
                }
                let mut detector = EarlyDropDetector {
                    finished: false,
                    flag: dropped_early,
                };
                gate.notified().await;
                detector.finished = true;
                completed_count.fetch_add(1, Ordering::SeqCst);
                completed.notify_one();
                Ok(frame)
            })
        }
    }

    let root = Context::new();
    let contract = test_contract("early_drop");
    let gate = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(tokio::sync::Notify::new());
    let completed_count = Arc::new(AtomicUsize::new(0));
    let dropped_early = Arc::new(AtomicBool::new(false));

    let provider = spawn_provider(
        &root,
        "c3.early-drop",
        &contract,
        PortableExecutionDomain::reentrant(),
        Arc::new(GatedEndpoint {
            gate: gate.clone(),
            completed: completed.clone(),
            completed_count: completed_count.clone(),
            dropped_early: dropped_early.clone(),
        }),
    )
    .await;

    let svc = resolve_ref(
        &root,
        "c3.early-drop",
        &contract,
        PortableExecutionDomain::reentrant(),
    );

    let mut fut = Box::pin(svc.invoke_frame(empty_frame("detach", 1, b"ok")));
    assert!(futures::poll!(fut.as_mut()).is_pending());

    // Drop the caller future early; provider future must NOT be dropped inline.
    drop(fut);
    assert!(
        !dropped_early.load(Ordering::SeqCst),
        "caller Drop must not drop an admitted provider future inline"
    );

    // Open the gate; the detached completion task must finish the provider future.
    gate.notify_one();
    tokio::time::timeout(TIMEOUT, completed.notified())
        .await
        .expect("detached provider future must run to completion");
    assert_eq!(completed_count.load(Ordering::SeqCst), 1);
    assert!(!dropped_early.load(Ordering::SeqCst));

    // Provider dispose must complete cleanly.
    tokio::time::timeout(TIMEOUT, provider.dispose())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn mixed_emit_prevalidates_eligible_wire_codecs_and_contains_encoder_panics() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cordis_core::codec::{WireCodecId, WireCodecMask};
    use cordis_core::event::{
        DispatchError, Event, ListenerOptions, OpaqueWirePayload, Routing, observer,
    };

    struct MixedEvt;
    impl Event for MixedEvt {
        const NAME: &'static str = "wire.mixed";
        type Args = u32;
        type Output = ();
    }

    let root = Context::new();
    let native_hits = Arc::new(AtomicUsize::new(0));
    let native_hits_cb = Arc::clone(&native_hits);
    let _native_reg = root
        .on_with::<MixedEvt, _>(
            observer(move |_ctx, _arg: u32| {
                let native_hits_cb = Arc::clone(&native_hits_cb);
                async move {
                    native_hits_cb.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), Infallible>(())
                }
            }),
            ListenerOptions::default(),
        )
        .expect("register native listener");

    // Register a WireOnly listener accepting only codec bit 0b0001.
    let _wire_reg = root
        .on_wire_with(
            MixedEvt::NAME,
            WireCodecMask::from_bits(0b0001),
            observer(|_ctx, _payload: OpaqueWirePayload| async move { Ok::<(), Infallible>(()) }),
            ListenerOptions::default(),
        )
        .expect("register wire listener");

    // Emit with mismatched codec bit 0b0010 -> must fail BEFORE native listener runs.
    let bad_codec = WireCodecId::from_bit(0b0010).unwrap();
    let err = root
        .emit_with_wire_codec::<MixedEvt, _, Infallible>(Routing::Unscoped, 42, move |v: &u32| {
            Ok(OpaqueWirePayload {
                codec: bad_codec,
                bytes: WireBytes::Shared(Arc::from(v.to_le_bytes().as_slice())),
                origin_tag: None,
            })
        })
        .await
        .expect_err("mismatched wire codec must fail preflight");
    assert!(matches!(err, DispatchError::WireCodecUnsupported { .. }));
    assert_eq!(
        native_hits.load(Ordering::SeqCst),
        0,
        "native hook must not run before WireOnly codec preflight"
    );

    // Panicking encoder must be contained rather than unwinding caller.
    let err = root
        .emit_with_wire_codec::<MixedEvt, _, Infallible>(
            Routing::Unscoped,
            42,
            |_v: &u32| -> Result<OpaqueWirePayload, Infallible> {
                panic!("encoder boom");
            },
        )
        .await
        .expect_err("panicking encoder must be contained");
    assert!(
        matches!(err, DispatchError::Invocation(_)),
        "expected WireCodecError, got {err:?}"
    );
}
