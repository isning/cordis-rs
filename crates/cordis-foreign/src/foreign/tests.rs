use super::{
    ExecutorFuture, ForeignContext, ForeignEventRegistrationError, ForeignHandleError,
    ForeignInstance, ForeignPlugin, ForeignPortableTaskOwner, ForeignPortableWaterfallSuspension,
    ForeignPortableWaterfallTail, PluginExecutor, PortableWaterfallSuspensionError,
    RootServiceInitError,
};
#[cfg(not(miri))]
use crate::test_harness::{self as harness, cordis_test};
use cordis_core::event::{ListenerOptions, OpaqueWirePayload, WireCodecMask, observer};
use cordis_core::service::{
    ExecutorLocalContract, PortableValueNode, ServiceName, ServicePublishError, ValuePacket,
};
use cordis_core::{Context, Plugin, PreparedPlugin, Service};
use parking_lot::{Condvar, Mutex};
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Barrier;

struct BlockingTaskDrop {
    entered: Arc<AtomicBool>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for BlockingTaskDrop {
    fn drop(&mut self) {
        self.entered.store(true, Ordering::SeqCst);
        let (released, wake) = &*self.release;
        let mut released = released.lock();
        while !*released {
            wake.wait(&mut released);
        }
    }
}

fn unit_packet() -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Unit],
    }
}

fn install_cleanup(context: &ForeignContext, owner: &Arc<ForeignPortableTaskOwner>) {
    let cleanup_owner = Arc::clone(owner);
    let cleanup = context
        .effect(move || async move { cleanup_owner.cancel_and_wait().await })
        .unwrap();
    owner.install(cleanup);
}

async fn start_blocked_supervisor<T: Send + 'static>(
    owner: &Arc<ForeignPortableTaskOwner>,
    retained: T,
    entered: Arc<AtomicBool>,
    release: Arc<(Mutex<bool>, Condvar)>,
) {
    let (ready, started) = tokio::sync::oneshot::channel();
    assert!(owner.start(async move {
        let _retained = retained;
        let _blocking_drop = BlockingTaskDrop { entered, release };
        ready.send(()).unwrap();
        pending::<()>().await;
    }));
    started.await.unwrap();
}

fn release_blocked_supervisor(release: &Arc<(Mutex<bool>, Condvar)>) {
    let (released, wake) = &**release;
    *released.lock() = true;
    wake.notify_all();
}

#[cfg(not(miri))]
cordis_test! {
async fn supervisor_panic_still_completes_and_disarms_retirement() {
    let context = ForeignContext::new(Context::new());
    let owner = Arc::new(ForeignPortableTaskOwner::default());
    install_cleanup(&context, &owner);
    assert!(owner.start(async { panic!("supervisor panic before completion") }));

    tokio::time::timeout(std::time::Duration::from_secs(2), owner.wait())
        .await
        .expect("a panicking supervisor must not strand the cleanup barrier");
    assert!(owner.state.lock().done);
    assert!(owner.state.lock().cleanup.is_none());
}

async fn published_result_does_not_count_as_joined_task_completion() {
    let owner = Arc::new(ForeignPortableTaskOwner::default());
    let (published, observed) = tokio::sync::oneshot::channel();
    let finish = Arc::new(Barrier::new(2));
    assert!(owner.start({
        let finish = finish.clone();
        async move {
            let _ = published.send(());
            finish.wait().await;
        }
    }));
    observed.await.unwrap();

    let join = tokio::spawn({
        let owner = owner.clone();
        async move { owner.wait().await }
    });
    tokio::task::yield_now().await;
    assert!(
        !join.is_finished(),
        "result publication must not release ownership"
    );
    finish.wait().await;
    join.await.unwrap();
    assert!(owner.state.lock().done);
}

async fn cancelling_one_completion_waiter_does_not_abandon_framework_owned_work() {
    let owner = Arc::new(ForeignPortableTaskOwner::default());
    let (published, observed) = tokio::sync::oneshot::channel();
    let finish = Arc::new(Barrier::new(2));
    assert!(owner.start({
        let finish = finish.clone();
        async move {
            let _ = published.send(());
            finish.wait().await;
        }
    }));
    observed.await.unwrap();

    let abandoned_waiter = tokio::spawn({
        let owner = owner.clone();
        async move { owner.wait().await }
    });
    tokio::task::yield_now().await;
    abandoned_waiter.abort();
    assert!(abandoned_waiter.await.unwrap_err().is_cancelled());

    let replacement_waiter = tokio::spawn({
        let owner = owner.clone();
        async move { owner.wait().await }
    });
    tokio::task::yield_now().await;
    assert!(
        !replacement_waiter.is_finished(),
        "caller cancellation must not detach framework-owned work"
    );
    finish.wait().await;
    replacement_waiter.await.unwrap();
    assert!(owner.state.lock().done);
}

async fn closed_tail_request_waits_for_framework_completion_before_returning() {
    let context = ForeignContext::new(Context::new());
    let owner = Arc::new(ForeignPortableTaskOwner::default());
    install_cleanup(&context, &owner);
    let (tail_request, tail_request_rx) = tokio::sync::oneshot::channel();
    drop(tail_request);
    let (tail_result, _tail_result_rx) = tokio::sync::oneshot::channel();
    let (final_result, final_result_rx) = tokio::sync::oneshot::channel();
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    assert!(owner.start({
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        async move {
            let _blocking_drop = BlockingTaskDrop { entered, release };
            final_result.send(Ok(unit_packet())).unwrap();
        }
    }));
    let suspension = ForeignPortableWaterfallSuspension {
        generation: context.generation_handle(),
        tail_request: Some(tail_request_rx),
        tail_result: Some(tail_result),
        final_result: final_result_rx,
        owner: Arc::clone(&owner),
    };

    let caller = tokio::spawn(suspension.suspend());
    while !entered.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    let finished_before_release = caller.is_finished();
    release_blocked_supervisor(&release);
    assert!(
        !finished_before_release,
        "closed tail request returned before framework completion"
    );
    let error = match caller.await.unwrap() {
        Ok(_) => panic!("closed tail request unexpectedly produced a tail"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        PortableWaterfallSuspensionError::TailNotRequested
    ));
    assert!(owner.state.lock().done);
    assert!(owner.state.lock().cleanup.is_none());
    context.validate().unwrap();
}

async fn failed_tail_send_waits_for_framework_completion_before_returning() {
    let context = ForeignContext::new(Context::new());
    let owner = Arc::new(ForeignPortableTaskOwner::default());
    install_cleanup(&context, &owner);
    let (_tail_request, tail_request_rx) = tokio::sync::oneshot::channel();
    let (tail_result, tail_result_rx) = tokio::sync::oneshot::channel();
    drop(tail_result_rx);
    let (final_result, final_result_rx) = tokio::sync::oneshot::channel();
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    start_blocked_supervisor(
        &owner,
        final_result,
        Arc::clone(&entered),
        Arc::clone(&release),
    )
    .await;
    let suspension = ForeignPortableWaterfallSuspension {
        generation: context.generation_handle(),
        tail_request: Some(tail_request_rx),
        tail_result: Some(tail_result),
        final_result: final_result_rx,
        owner: Arc::clone(&owner),
    };
    let tail = ForeignPortableWaterfallTail {
        args: unit_packet(),
        suspension,
    };

    let caller = tokio::spawn(tail.resume(Ok(unit_packet())));
    while !entered.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    assert!(
        !caller.is_finished(),
        "failed tail send returned before framework completion"
    );
    release_blocked_supervisor(&release);
    let error = caller.await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        PortableWaterfallSuspensionError::TailNotRequested
    ));
    assert!(owner.state.lock().done);
    assert!(owner.state.lock().cleanup.is_none());
    context.validate().unwrap();
}

async fn cancellation_publish_between_state_check_and_await_is_observed() {
    let owner = ForeignPortableTaskOwner::default();
    let mut cancellation = owner.cancelled.subscribe();
    assert!(!*cancellation.borrow_and_update());
    owner.cancel();
    cancellation.changed().await.unwrap();
    assert!(*cancellation.borrow_and_update());
}

async fn completion_publish_between_state_check_and_await_is_observed() {
    let owner = ForeignPortableTaskOwner::default();
    let mut completion = owner.done.subscribe();
    assert!(!*completion.borrow_and_update());
    owner.done.send_replace(true);
    completion.changed().await.unwrap();
    assert!(*completion.borrow_and_update());
}
}

struct SampleRootSvc(usize);

impl Service for SampleRootSvc {
    const NAME: &'static str = "cordis.test.sample_root_svc";
}

struct SampleConflictRootSvc(usize);

impl Service for SampleConflictRootSvc {
    const NAME: &'static str = "cordis.test.sample_conflict_root_svc";
}

struct CaptureExec(Arc<Mutex<Option<ForeignContext>>>);
struct CaptureInst(Arc<Mutex<Option<ForeignContext>>>);

impl ForeignInstance for CaptureInst {
    type Error = std::convert::Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Self::Error>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move {
            *slot.lock() = Some(context);
            Ok(())
        })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async { Ok(()) })
    }
}

impl PluginExecutor for CaptureExec {
    type Config = ();
    type Definition = ();
    type Instance = CaptureInst;
    type Error = std::convert::Infallible;

    fn prepare(&self, _config: ()) -> Result<(), Self::Error> {
        Ok(())
    }

    fn instantiate(&self, _definition: ()) -> ExecutorFuture<'_, Result<CaptureInst, Self::Error>> {
        let slot = Arc::clone(&self.0);
        Box::pin(async move { Ok(CaptureInst(slot)) })
    }
}

#[cfg(not(miri))]
cordis_test! {
async fn root_service_or_init_propagates_contract_mismatch_and_stale_generation() {
    let root = Context::new();
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new("foreign.root_svc.test", Arc::new(CaptureExec(Arc::clone(&slot))));
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let fctx = slot.lock().take().unwrap();

    // Occupy SampleConflictRootSvc::NAME on root with an ExecutorLocal lane so native
    // root service publication hits `ContractMismatch` instead of `DuplicatePublication`.
    let root_fctx = ForeignContext::new(root.clone());
    let contract = ExecutorLocalContract::new("test-domain", "1", "other-contract");
    let val = root_fctx.bind_executor_local_value(contract.clone()).unwrap();
    let occ = root_fctx
        .provide_executor_local(
            ServiceName::new(SampleConflictRootSvc::NAME),
            contract,
            val,
        )
        .unwrap();

    let init_runs = AtomicUsize::new(0);
    let err = match fctx.root_service_or_init(|| {
        init_runs.fetch_add(1, Ordering::SeqCst);
        Arc::new(SampleConflictRootSvc(7))
    }) {
        Ok(_) => panic!("contract mismatch must fail closed"),
        Err(err) => err,
    };
    assert_eq!(init_runs.load(Ordering::SeqCst), 1);
    assert!(
        matches!(
            err,
            RootServiceInitError::Publish(ServicePublishError::ContractMismatch { .. })
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fctx.root_service_or_init(|| Arc::new(SampleConflictRootSvc(8)))
            .map(|s| s.0)
            .ok(),
        None
    );
    assert!(
        root.try_service::<SampleConflictRootSvc>().is_err(),
        "failed root service init must not leave a half-baked native root service"
    );
    occ.remove().unwrap();

    // Verify lazy init succeeds on an unoccupied slot and subsequent calls reuse it.
    let first = fctx
        .root_service_or_init(|| {
            init_runs.fetch_add(1, Ordering::SeqCst);
            Arc::new(SampleRootSvc(99))
        })
        .expect("init succeeds on unoccupied slot");
    assert_eq!(first.0, 99);
    let second = fctx
        .root_service_or_init(|| {
            init_runs.fetch_add(1, Ordering::SeqCst);
            Arc::new(SampleRootSvc(123))
        })
        .expect("cached root service returned");
    assert_eq!(second.0, 99);
    assert_eq!(init_runs.load(Ordering::SeqCst), 2);

    // Dispose generation -> stale generation refuses root_service_or_init, new_service_realm, and on_wire_with.
    handle.dispose().await.unwrap();
    assert!(matches!(
        fctx.root_service_or_init(|| Arc::new(SampleRootSvc(1))),
        Err(RootServiceInitError::StaleGeneration)
    ));
    assert!(matches!(
        fctx.new_service_realm(),
        Err(ForeignHandleError::StaleGeneration)
    ));
    assert!(matches!(
        fctx.on_wire_with(
            "stale.evt",
            WireCodecMask::from_bits(1),
            observer(|_ctx, _p: OpaqueWirePayload| async {
                Ok::<(), std::convert::Infallible>(())
            }),
            ListenerOptions::default(),
        ),
        Err(ForeignEventRegistrationError::StaleGeneration)
    ));
}
}
