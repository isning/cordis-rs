//! Generation-bound handles never follow a same-Fiber replacement.

use crate::harness;
use crate::support;

use cordis_core::__internal::{
    foreign_registry_fiber_ids, fresh_foreign_registry_identity, replace_foreign_registry_alias,
    replace_foreign_registry_identity, request_foreign_dispose, resolve_foreign_registry_identity,
    wait_foreign_dispose,
};
use cordis_core::{Context, FiberState, Plugin, PreparedChange, PreparedPlugin, UpdateOutcome};
use cordis_executor::{ForeignHandleError, ForeignPlugin};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context as TaskContext, Poll, Wake, Waker};
use support::fake_executor::{
    FakeEvent, FakeExecutor, FakeGenerationHandles, FakeGuestConfig, FakePhase, FakeSnapshot,
};

harness::cordis_test! {
async fn restart_stales_every_old_handle_and_dispose_stales_the_replacement() {
    let executor = FakeExecutor::new();
    let plugin = ForeignPlugin::new("test/generation-handles", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: "fixture/generation-handles".into(),
            payload: 12,
        },
    )
    .expect("fake definition preparation succeeds");
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .expect("first generation becomes active");

    assert_eq!(fiber.state(), FiberState::Active);
    let first = only_generation(&executor);
    assert_valid(&first);

    fiber.restart().await.expect("replacement becomes active");
    assert_eq!(fiber.state(), FiberState::Active);
    let second = only_generation(&executor);
    assert_stale(&first);
    assert!(
        !first.context.dispose_generation().await,
        "an old observed generation cannot dispose its replacement"
    );
    assert_eq!(fiber.state(), FiberState::Active);
    assert_valid(&second);
    assert_eq!(
        executor.snapshot(),
        snapshot(
            vec![
                event(FakePhase::Prepare, None),
                event(FakePhase::Instantiate, Some(1)),
                event(FakePhase::Activate, Some(1)),
                event(FakePhase::Close, Some(1)),
                event(FakePhase::Instantiate, Some(2)),
                event(FakePhase::Activate, Some(2)),
            ],
            1,
            1,
        )
    );

    fiber.dispose().await.expect("ordinary disposal succeeds");
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_stale(&first);
    assert_stale(&second);
    assert_eq!(
        executor.snapshot(),
        snapshot(
            vec![
                event(FakePhase::Prepare, None),
                event(FakePhase::Instantiate, Some(1)),
                event(FakePhase::Activate, Some(1)),
                event(FakePhase::Close, Some(1)),
                event(FakePhase::Instantiate, Some(2)),
                event(FakePhase::Activate, Some(2)),
                event(FakePhase::Close, Some(2)),
            ],
            0,
            2,
        )
    );
    let runtime = root.runtime_snapshot();
    assert_eq!(runtime.fibers().len(), 1, "only the permanent root remains");
    assert!(runtime.services().is_empty());
    assert!(
        executor.take_generation_handles().is_empty(),
        "the fake retains no executor-side handle-table probes"
    );
}
}

harness::cordis_test! {
async fn update_advances_the_generation_without_changing_fiber_identity() {
    let executor = FakeExecutor::new();
    let plugin = ForeignPlugin::new("test/generation-update", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: "fixture/generation-update".into(),
            payload: 21,
        },
    )
    .expect("fake definition preparation succeeds");
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .expect("first generation becomes active");
    let fiber_id = fiber.id();
    let first = only_generation(&executor);

    let next_plugin = ForeignPlugin::new("test/generation-update", executor.clone());
    let next_definition = Plugin::prepare(
        &next_plugin,
        FakeGuestConfig {
            guest: "fixture/generation-update".into(),
            payload: 22,
        },
    )
    .expect("replacement definition preparation succeeds");
    let outcome = fiber
        .update(PreparedChange::from_input::<ForeignPlugin<FakeExecutor>>(
            next_definition,
        ))
        .await
        .expect("same-Fiber update settles");

    assert_eq!(outcome, UpdateOutcome::Committed(FiberState::Active));
    assert_eq!(fiber.id(), fiber_id);
    let second = only_generation(&executor);
    assert_stale(&first);
    assert_valid(&second);

    fiber.dispose().await.expect("ordinary disposal succeeds");
    assert_stale(&second);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn core_terminal_claim_is_the_only_foreign_dispose_decision() {
    let executor = FakeExecutor::new();
    let plugin = ForeignPlugin::new("test/foreign-dispose-claim", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: "fixture/generation-handles".into(),
            payload: 12,
        },
    )
    .unwrap();
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let generation = only_generation(&executor);

    assert!(request_foreign_dispose(&fiber), "first core claim wins");
    assert_stale(&generation);
    assert!(
        !request_foreign_dispose(&fiber),
        "a concurrent request observes the core claim"
    );

    wait_foreign_dispose(&fiber).await;
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert!(
        !request_foreign_dispose(&fiber),
        "a terminal request observes core completion"
    );
    assert_eq!(executor.snapshot().closed_instances, 1);
    assert_eq!(executor.snapshot().live_instances, 0);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

harness::cordis_test! {
async fn cloned_generation_waiters_broadcast_replacement_and_disposal_claims() {
    let executor = FakeExecutor::new();
    let plugin = ForeignPlugin::new("test/generation-closing-broadcast", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: "fixture/generation-closing-broadcast".into(),
            payload: 44,
        },
    )
    .unwrap();
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let first = only_generation(&executor).context;
    let first_a = first.clone();
    let first_b = first.clone();
    let mut replacement_a = Box::pin(first_a.wait_generation_closing());
    let mut replacement_b = Box::pin(first_b.wait_generation_closing());
    let replacement_wake_a = register_pending(replacement_a.as_mut());
    let replacement_wake_b = register_pending(replacement_b.as_mut());

    fiber.restart().await.unwrap();
    assert!(replacement_wake_a.0.load(Ordering::Relaxed));
    assert!(replacement_wake_b.0.load(Ordering::Relaxed));
    assert!(matches!(poll_once(replacement_a.as_mut()), Poll::Ready(())));
    assert!(matches!(poll_once(replacement_b.as_mut()), Poll::Ready(())));
    let second = only_generation(&executor).context;
    let second_a = second.clone();
    let second_b = second.clone();
    let mut disposal_a = Box::pin(second_a.wait_dispose_claimed());
    let mut disposal_b = Box::pin(second_b.wait_dispose_claimed());
    let disposal_wake_a = register_pending(disposal_a.as_mut());
    let disposal_wake_b = register_pending(disposal_b.as_mut());

    assert!(request_foreign_dispose(&fiber));
    let mut late_disposal = Box::pin(second.wait_dispose_claimed());
    assert!(matches!(poll_once(late_disposal.as_mut()), Poll::Ready(())));
    assert!(disposal_wake_a.0.load(Ordering::Relaxed));
    assert!(disposal_wake_b.0.load(Ordering::Relaxed));
    assert!(matches!(poll_once(disposal_a.as_mut()), Poll::Ready(())));
    assert!(matches!(poll_once(disposal_b.as_mut()), Poll::Ready(())));
    wait_foreign_dispose(&fiber).await;
    assert_eq!(fiber.state(), FiberState::Disposed);
}
}

harness::cordis_test! {
async fn late_old_generation_subscriber_observes_completed_replacement() {
    let executor = FakeExecutor::new();
    let plugin = ForeignPlugin::new("test/generation-closing-late", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: "fixture/generation-closing-late".into(),
            payload: 45,
        },
    )
    .unwrap();
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    let old = only_generation(&executor).context;

    fiber.restart().await.unwrap();
    let mut late = Box::pin(old.wait_generation_closing());
    assert!(matches!(poll_once(late.as_mut()), Poll::Ready(())));

    fiber.dispose().await.unwrap();
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
}

#[derive(Default)]
struct WakeProbe(AtomicBool);

impl Wake for WakeProbe {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn register_pending(future: std::pin::Pin<&mut impl Future<Output = ()>>) -> Arc<WakeProbe> {
    let probe = Arc::new(WakeProbe::default());
    let waker = Waker::from(probe.clone());
    assert!(
        future
            .poll(&mut TaskContext::from_waker(&waker))
            .is_pending()
    );
    probe
}

fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    let waker = Waker::noop();
    future.poll(&mut TaskContext::from_waker(waker))
}

harness::cordis_test! {
async fn foreign_registry_replacement_is_runtime_local_and_stales_the_old_generation() {
    let executor = FakeExecutor::new();
    let source_identity = fresh_foreign_registry_identity();
    let target_identity = fresh_foreign_registry_identity();
    let plugin = ForeignPlugin::new("test/foreign-replace", executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: "fixture/foreign-replace".into(),
            payload: 31,
        },
    )
    .unwrap();
    let first_root = Context::new();
    let second_root = Context::new();
    let fiber = first_root
        .spawn(
            PreparedPlugin::from_input(plugin, definition)
                .with_foreign_registry_identity(source_identity),
        )
        .await
        .unwrap();
    let fiber_id = fiber.id();
    let first = only_generation(&executor);

    assert_eq!(
        replace_foreign_registry_alias(&first_root, source_identity, target_identity),
        source_identity
    );
    assert_eq!(
        resolve_foreign_registry_identity(&first_root, source_identity),
        target_identity
    );
    assert_eq!(
        resolve_foreign_registry_identity(&second_root, source_identity),
        source_identity,
        "a second Runtime has an independent foreign alias graph"
    );

    let next = ForeignPlugin::new("test/foreign-replace", executor.clone());
    let next_definition = Plugin::prepare(
        &next,
        FakeGuestConfig {
            guest: "fixture/foreign-replace".into(),
            payload: 32,
        },
    )
    .unwrap();
    let state = replace_foreign_registry_identity(
        &fiber,
        PreparedChange::from_input::<ForeignPlugin<FakeExecutor>>(next_definition),
        target_identity,
    )
    .await
    .unwrap();

    assert_eq!(state, FiberState::Active);
    assert_eq!(fiber.id(), fiber_id);
    assert!(
        foreign_registry_fiber_ids::<ForeignPlugin<FakeExecutor>>(&first_root, source_identity,)
            .is_empty()
    );
    assert_eq!(
        foreign_registry_fiber_ids::<ForeignPlugin<FakeExecutor>>(&first_root, target_identity,),
        vec![fiber_id]
    );
    let second = only_generation(&executor);
    assert_stale(&first);
    assert_valid(&second);

    fiber.dispose().await.unwrap();
    assert_stale(&second);
    assert_eq!(first_root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(second_root.runtime_snapshot().fibers().len(), 1);
}
}

fn only_generation(executor: &FakeExecutor) -> FakeGenerationHandles {
    let handles = executor.take_generation_handles();
    assert_eq!(handles.len(), 1, "one apply publishes one handle probe set");
    handles
        .into_iter()
        .next()
        .expect("the one generation published its handles")
}

fn assert_valid(handles: &FakeGenerationHandles) {
    assert_eq!(handles.context.validate(), Ok(()));
    assert_eq!(handles.service.validate(), Ok(()));
    assert_eq!(handles.callback.validate(), Ok(()));
    assert_eq!(handles.resource.validate(), Ok(()));
}

fn assert_stale(handles: &FakeGenerationHandles) {
    assert_eq!(
        handles.context.validate(),
        Err(ForeignHandleError::StaleGeneration)
    );
    assert_eq!(
        handles.service.validate(),
        Err(ForeignHandleError::StaleGeneration)
    );
    assert_eq!(
        handles.callback.validate(),
        Err(ForeignHandleError::StaleGeneration)
    );
    assert_eq!(
        handles.resource.validate(),
        Err(ForeignHandleError::StaleGeneration)
    );
}

fn event(phase: FakePhase, generation: Option<usize>) -> FakeEvent {
    FakeEvent {
        phase,
        guest: "fixture/generation-handles".into(),
        generation,
        payload: 12,
    }
}

fn snapshot(
    events: Vec<FakeEvent>,
    live_instances: usize,
    closed_instances: usize,
) -> FakeSnapshot {
    FakeSnapshot {
        events,
        live_instances,
        closed_instances,
        cancelled_instances: 0,
    }
}
