//! Foreign guest allocation and activation failures roll back completely.

use crate::harness;
use crate::support;

use cordis_core::lifecycle::{FiberRole, PluginFailureKind, SpawnError};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use support::fake_executor::{FakeExecutor, FakeGuestConfig, FakePhase};

harness::cordis_test! {
async fn instantiate_failure_returns_its_phase_and_leaves_no_resident_guest() {
    let executor = FakeExecutor::new();
    executor.fail_next_instantiate();
    let root = Context::new();

    let error = spawn_guest(&root, executor.clone(), "fixture/instantiate-failure", 9)
        .await
        .expect_err("the injected allocation failure refuses a Fiber handle");

    assert_initial_apply(
        error,
        "foreign instance allocation failed: fake Instantiate failure for fixture/instantiate-failure before instance delivery",
    );
    assert_empty_runtime(&root);
    assert_trace(
        &executor,
        &[(FakePhase::Prepare, None), (FakePhase::Instantiate, None)],
        0,
        0,
    );

    let healthy = spawn_guest(
        &root,
        executor.clone(),
        "fixture/healthy-after-instantiate",
        10,
    )
    .await
    .expect("a later healthy spawn is not poisoned by allocation failure");
    assert_eq!(healthy.state(), FiberState::Active);
    assert_one_active_runtime(&root);
    healthy.dispose().await.expect("healthy disposal succeeds");
    assert_eq!(healthy.state(), FiberState::Disposed);
    assert_empty_runtime(&root);
    assert_trace(
        &executor,
        &[
            (FakePhase::Prepare, None),
            (FakePhase::Instantiate, None),
            (FakePhase::Prepare, None),
            (FakePhase::Instantiate, Some(1)),
            (FakePhase::Activate, Some(1)),
            (FakePhase::Close, Some(1)),
        ],
        0,
        1,
    );
}
}

harness::cordis_test! {
async fn activate_failure_closes_the_delivered_instance_once_and_unlinks_the_fiber() {
    let executor = FakeExecutor::new();
    executor.fail_next_activate();
    let root = Context::new();

    let error = spawn_guest(&root, executor.clone(), "fixture/activate-failure", 19)
        .await
        .expect_err("the injected activation failure refuses a Fiber handle");

    assert_initial_apply(
        error,
        "foreign instance activation failed: fake Activate failure for fixture/activate-failure in generation 1",
    );
    assert_empty_runtime(&root);
    assert_trace(
        &executor,
        &[
            (FakePhase::Prepare, None),
            (FakePhase::Instantiate, Some(1)),
            (FakePhase::Activate, Some(1)),
            (FakePhase::Close, Some(1)),
        ],
        0,
        1,
    );

    let healthy = spawn_guest(
        &root,
        executor.clone(),
        "fixture/healthy-after-activate",
        20,
    )
    .await
    .expect("a later healthy spawn is not poisoned by activation failure");
    assert_eq!(healthy.state(), FiberState::Active);
    assert_one_active_runtime(&root);
    assert_eq!(executor.snapshot().live_instances, 1);
    healthy.dispose().await.expect("healthy disposal succeeds");
    assert_eq!(healthy.state(), FiberState::Disposed);
    assert_empty_runtime(&root);
    assert_trace(
        &executor,
        &[
            (FakePhase::Prepare, None),
            (FakePhase::Instantiate, Some(1)),
            (FakePhase::Activate, Some(1)),
            (FakePhase::Close, Some(1)),
            (FakePhase::Prepare, None),
            (FakePhase::Instantiate, Some(2)),
            (FakePhase::Activate, Some(2)),
            (FakePhase::Close, Some(2)),
        ],
        0,
        2,
    );
}
}

async fn spawn_guest(
    root: &Context,
    executor: std::sync::Arc<FakeExecutor>,
    guest: &str,
    payload: u64,
) -> Result<cordis_core::FiberHandle, SpawnError> {
    let plugin = ForeignPlugin::new("test/failure-rollback", executor);
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: guest.into(),
            payload,
        },
    )
    .expect("fixture preparation succeeds");
    root.spawn(PreparedPlugin::from_input(plugin, definition))
        .await
}

fn assert_initial_apply(error: SpawnError, diagnostic: &str) {
    let SpawnError::InitialApply(failure) = error else {
        panic!("expected InitialApply, got {error:?}");
    };
    assert_eq!(failure.kind(), PluginFailureKind::ReturnedError);
    assert_eq!(failure.diagnostic(), diagnostic);
}

fn assert_empty_runtime(root: &Context) {
    let snapshot = root.runtime_snapshot();
    assert_eq!(
        snapshot
            .fibers()
            .iter()
            .filter(|fiber| fiber.role() == FiberRole::Ordinary)
            .count(),
        0,
        "the failed Fiber is terminally unlinked before spawn returns",
    );
    assert!(
        snapshot.services().is_empty(),
        "the failed generation leaves no Service publication"
    );
}

fn assert_one_active_runtime(root: &Context) {
    let snapshot = root.runtime_snapshot();
    let ordinary = snapshot
        .fibers()
        .iter()
        .filter(|fiber| fiber.role() == FiberRole::Ordinary)
        .collect::<Vec<_>>();
    assert_eq!(ordinary.len(), 1);
    assert_eq!(ordinary[0].state(), FiberState::Active);
    assert!(snapshot.services().is_empty());
}

fn assert_trace(
    executor: &FakeExecutor,
    expected: &[(FakePhase, Option<usize>)],
    live_instances: usize,
    closed_instances: usize,
) {
    let snapshot = executor.snapshot();
    assert_eq!(
        snapshot
            .events
            .iter()
            .map(|event| (event.phase, event.generation))
            .collect::<Vec<_>>(),
        expected,
    );
    assert_eq!(snapshot.live_instances, live_instances);
    assert_eq!(snapshot.closed_instances, closed_instances);
}
