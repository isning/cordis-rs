use super::*;
use crate::foreign::{ExecutorFuture, ForeignInstance, ForeignPlugin, PluginExecutor};
#[cfg(not(miri))]
use crate::test_harness::{self as harness, cordis_test};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use cordis_core::{Context, FiberHandle, Plugin, PreparedPlugin};
use std::convert::Infallible;

// =========================================================================
// 1. Runner & Rig
// =========================================================================

struct ScopeFixture {
    _root: Context,
    handle: FiberHandle,
    scope: HostAsyncScope,
}

async fn make_scope_fixture() -> ScopeFixture {
    struct CaptureExec(Arc<Mutex<Option<ForeignContext>>>);
    struct CaptureInst(Arc<Mutex<Option<ForeignContext>>>);

    impl PluginExecutor for CaptureExec {
        type Config = ();
        type Definition = ();
        type Instance = CaptureInst;
        type Error = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<CaptureInst, Infallible>> {
            let slot = Arc::clone(&self.0);
            Box::pin(async move { Ok(CaptureInst(slot)) })
        }
    }

    impl ForeignInstance for CaptureInst {
        type Error = Infallible;
        fn activate(&mut self, ctx: ForeignContext) -> ExecutorFuture<'_, Result<(), Infallible>> {
            *self.0.lock() = Some(ctx);
            Box::pin(async { Ok(()) })
        }
        fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
            Box::pin(async { Ok(()) })
        }
    }

    let root = Context::new();
    let captured = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new(
        "boundary.fixture",
        Arc::new(CaptureExec(Arc::clone(&captured))),
    );
    let input = Plugin::prepare(&plugin, ()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let fctx = captured.lock().take().expect("captured ForeignContext");
    let scope = HostAsyncScope::bind(&fctx).expect("bind HostAsyncScope");
    ScopeFixture {
        _root: root,
        handle,
        scope,
    }
}

struct DoublePanicPayload;
impl Drop for DoublePanicPayload {
    fn drop(&mut self) {
        panic!("secondary panic inside boundary panic payload Drop");
    }
}

// =========================================================================
// 2. Positive & Single-Field Perturbation Table
// =========================================================================

#[derive(Clone, Copy)]
enum CaseMode {
    SyncPanic,
    PollPanic,
    DoublePanicPayload,
    NormalOk,
}

struct BoundaryPhaseCase {
    name: &'static str,
    phase: BoundaryPhase,
    mode: CaseMode,
    expected_ok: Option<u32>,
    expected_panic_substr: Option<&'static str>,
}

#[cfg(not(miri))]
cordis_test! {
async fn boundary_phase_containment_and_double_panic_drop_table() {
    let fixture = make_scope_fixture().await;
    let cases = [
        BoundaryPhaseCase {
            name: "apply_sync_panic_contained",
            phase: BoundaryPhase::Apply,
            mode: CaseMode::SyncPanic,
            expected_ok: None,
            expected_panic_substr: Some("sync setup boom"),
        },
        BoundaryPhaseCase {
            name: "service_call_poll_panic_contained",
            phase: BoundaryPhase::ServiceCall,
            mode: CaseMode::PollPanic,
            expected_ok: None,
            expected_panic_substr: Some("poll step boom"),
        },
        BoundaryPhaseCase {
            name: "event_callback_double_panic_payload_drop_contained",
            phase: BoundaryPhase::EventCallback,
            mode: CaseMode::DoublePanicPayload,
            expected_ok: None,
            expected_panic_substr: Some("non-string panic payload"),
        },
        BoundaryPhaseCase {
            name: "dispose_normal_completion",
            phase: BoundaryPhase::Dispose,
            mode: CaseMode::NormalOk,
            expected_ok: Some(77),
            expected_panic_substr: None,
        },
    ];

    let mut failures = Vec::new();
    for case in &cases {
        let mode = case.mode;
        let phase = case.phase;
        let res = fixture
            .scope
            .invoke_guarded(phase, move || {
                if matches!(mode, CaseMode::SyncPanic) {
                    panic!("sync setup boom");
                }
                if matches!(mode, CaseMode::DoublePanicPayload) {
                    std::panic::panic_any(DoublePanicPayload);
                }
                Ok(async move {
                    tokio::task::yield_now().await;
                    if matches!(mode, CaseMode::PollPanic) {
                        panic!("poll step boom");
                    }
                    Ok::<u32, BoundaryError>(77)
                })
            })
            .await;

        match (res, case.expected_ok, case.expected_panic_substr) {
            (Ok(val), Some(exp), None) if val == exp => {}
            (
                Err(BoundaryError::Panicked {
                    phase: actual_phase,
                    diagnostic,
                }),
                None,
                Some(sub),
            ) if actual_phase == phase && diagnostic.contains(sub) => {}
            (other, _, _) => failures.push(format!("{}: unexpected outcome {other:?}", case.name)),
        }
    }
    assert_eq!(fixture.scope.active_tasks(), 0);
    fixture.handle.dispose().await.unwrap();
    assert!(
        failures.is_empty(),
        "BoundaryPhaseCase failures:\n{}",
        failures.join("\n")
    );
}
}

// =========================================================================
// 3. Boundary & Fail-Closed Table
// =========================================================================

#[test]
fn miri_inline_stack_stays_inline_up_to_eight_and_spills_cleanly() {
    let mut stack = InlineStack::<u64, 8>::new();
    for i in 0..8u64 {
        stack.push(i);
    }
    assert_eq!(stack.len(), 8);
    assert!(
        stack.spill.is_empty(),
        "depth <= 8 must allocate zero heap spill"
    );
    assert_eq!(stack.count_matching(|&v| v == 3), 1);

    stack.push(3);
    stack.push(99);
    assert_eq!(stack.len(), 10);
    assert_eq!(stack.count_matching(|&v| v == 3), 2);
    assert_eq!(stack.pop(), Some(99));
    assert_eq!(stack.pop(), Some(3));
    for expected in (0..8u64).rev() {
        assert_eq!(stack.pop(), Some(expected));
    }
    assert_eq!(stack.pop(), None);
}

#[cfg(not(miri))]
cordis_test! {
async fn host_task_handle_abort_and_stale_generation_rejection() {
    let fixture = make_scope_fixture().await;
    let cancel_ran = Arc::new(AtomicBool::new(false));
    let cancel_ran_cb = Arc::clone(&cancel_ran);

    let driven = HostDrivenFuture::<u32>::new(
        |_cx| Poll::Pending,
        Some(Box::new(move || {
            cancel_ran_cb.store(true, Ordering::SeqCst);
        })),
    );
    let task = fixture
        .scope
        .spawn_host_driven(driven)
        .expect("spawn_host_driven");
    tokio::task::yield_now().await;
    task.abort();
    assert_eq!(task.await_result().await, Err(BoundaryError::Cancelled));
    assert!(cancel_ran.load(Ordering::SeqCst));

    fixture.handle.dispose().await.unwrap();
    assert!(fixture.scope.is_closing());
    assert!(matches!(
        fixture
            .scope
            .invoke_sync(BoundaryPhase::ServiceCall, || Ok(1u32)),
        Err(BoundaryError::Context(_) | BoundaryError::StaleGeneration)
    ));
}

// =========================================================================
// 4. Concurrency / Resource / Complexity Probes
// =========================================================================

async fn dispose_waits_for_in_flight_task_drop_before_releasing_drain_barrier() {
    let fixture = make_scope_fixture().await;
    let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let active_at_drop = Arc::new(AtomicUsize::new(999));

    struct DropOrderProbe {
        events: Arc<Mutex<Vec<&'static str>>>,
        scope: HostAsyncScope,
        active_at_drop: Arc<AtomicUsize>,
    }
    impl Drop for DropOrderProbe {
        fn drop(&mut self) {
            self.active_at_drop
                .store(self.scope.active_tasks(), Ordering::SeqCst);
            self.events.lock().push("guest_task_dropped");
        }
    }

    let entered = Arc::new(Notify::new());
    let entered_task = Arc::clone(&entered);
    let probe = DropOrderProbe {
        events: Arc::clone(&events),
        scope: fixture.scope.clone(),
        active_at_drop: Arc::clone(&active_at_drop),
    };
    let task = fixture
        .scope
        .spawn_task(async move {
            let _probe = probe;
            entered_task.notify_one();
            std::future::pending::<Result<(), BoundaryError>>().await
        })
        .expect("spawn_task");

    entered.notified().await;
    assert_eq!(fixture.scope.active_tasks(), 1);

    fixture.handle.dispose().await.unwrap();
    events.lock().push("dispose_returned");

    assert_eq!(task.await_result().await, Err(BoundaryError::Cancelled));
    assert_eq!(fixture.scope.active_tasks(), 0);
    assert_eq!(
        *events.lock(),
        vec!["guest_task_dropped", "dispose_returned"],
        "guest task destructor MUST finish before generation disposal returns"
    );
    assert!(
        active_at_drop.load(Ordering::SeqCst) >= 1,
        "ActiveTaskGuard must remain > 0 until guest future payload has finished dropping"
    );
}
}

#[cfg(not(miri))]
cordis_test! {
async fn scope_close_and_drain_reentrant_depth_and_join_panic_contracts_hold() {
    // 1. Direct JoinError::is_panic() containment on HostTaskHandle::await_result.
    let raw_panic_handle = HostTaskHandle::<()> {
        join: tokio::spawn(async {
            panic!("raw-join-panic-payload");
        }),
    };
    match raw_panic_handle.await_result().await {
        Err(BoundaryError::Panicked { phase, diagnostic }) => {
            assert_eq!(phase, BoundaryPhase::FuturePoll);
            assert!(diagnostic.contains("raw-join-panic-payload"));
        }
        other => panic!("expected BoundaryError::Panicked, got {other:?}"),
    }

    // 2. Non-reentrant `HostAsyncScope::close_and_drain` (`depth == 0`) must block
    //    while 1 background task is still dropping/running (rejecting `depth -> 1`).
    let f_out = make_scope_fixture().await;
    let hold_entered = Arc::new(Notify::new());
    let hold_drop_gate = Arc::new(Notify::new());
    struct BlockingDrop(Arc<Notify>);
    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            // Non-blocking notify check via atomic flag below; keep simple async task instead.
            let _ = &self.0;
        }
    }
    let _ = BlockingDrop(Arc::clone(&hold_drop_gate));

    // Keep an `ActiveTaskGuard` alive manually to prove `close_and_drain` from
    // depth 0 waits until `active_tasks <= 0` rather than `<= 1`.
    let guard_out = f_out.scope.inner.try_enter_arc().expect("enter guard");
    assert_eq!(f_out.scope.active_tasks(), 1);
    let drain_done = Arc::new(AtomicBool::new(false));
    let drain_done_bg = Arc::clone(&drain_done);
    let scope_bg = f_out.scope.clone();
    let mut drain_fut = Box::pin(async move { scope_bg.close_and_drain().await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), &mut drain_fut)
            .await
            .is_err(),
        "close_and_drain must stay Pending while 1 guard is active"
    );
    assert!(
        f_out.scope.is_closing(),
        "HostAsyncScope::close_and_drain must transition scope to closing"
    );
    let drain_join = tokio::spawn(async move {
        drain_fut.await;
        drain_done_bg.store(true, Ordering::Release);
    });
    assert!(
        !drain_done.load(Ordering::Acquire),
        "close_and_drain at depth 0 must wait while 1 guard is still active"
    );
    drop(guard_out);
    drain_join.await.unwrap();
    assert!(drain_done.load(Ordering::Acquire));
    assert_eq!(f_out.scope.active_tasks(), 0);
    let _ = hold_entered;
    f_out.handle.dispose().await.unwrap();

    // 3. Reentrant `close_and_drain` inside nested scopes `[s1, s2, target]`
    //    while `target` ALSO holds a 2nd active guard (`active_tasks == 2`):
    //    `current_task_scope_depth(target.id)` must equal `1` (exact `==`, NOT
    //    `!=` which would count `s1` + `s2` = `2` and return prematurely!).
    let f1 = make_scope_fixture().await;
    let f2 = make_scope_fixture().await;
    let ft = make_scope_fixture().await;
    let extra_target_guard = Arc::new(Mutex::new(Some(
        ft.scope.inner.try_enter_arc().expect("extra target guard"),
    )));
    let s1 = f1.scope.clone();
    let s2 = f2.scope.clone();
    let st = ft.scope.clone();
    let extra_ref = Arc::clone(&extra_target_guard);

    s1.invoke_guarded(BoundaryPhase::ServiceCall, move || {
        Ok(async move {
            s2.invoke_guarded(BoundaryPhase::ServiceCall, move || {
                Ok(async move {
                    st.invoke_guarded(BoundaryPhase::ServiceCall, {
                        let st_inner = st.clone();
                        move || {
                            Ok(async move {
                                assert_eq!(st_inner.active_tasks(), 2);
                                let mut drain_fut = Box::pin(st_inner.close_and_drain());
                                assert!(
                                    tokio::time::timeout(
                                        std::time::Duration::from_millis(15),
                                        &mut drain_fut
                                    )
                                    .await
                                    .is_err(),
                                    "reentrant close_and_drain must wait for 2nd guard even when 2 outer scopes are on ACTIVE_SCOPE_IDS"
                                );
                                drop(extra_ref.lock().take());
                                drain_fut.await;
                                assert_eq!(st_inner.active_tasks(), 1);
                                Ok::<(), BoundaryError>(())
                            })
                        }
                    })
                    .await
                })
            })
            .await
        })
    })
    .await
    .expect("nested invoke_guarded");

    ft.handle.dispose().await.unwrap();
    f2.handle.dispose().await.unwrap();
    f1.handle.dispose().await.unwrap();
}
}
