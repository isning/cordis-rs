//! Caller cancellation before guest delivery reaches a clean terminal state.

mod support;

#[path = "support/residency.rs"]
mod residency;

use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use residency::{assert_empty_runtime, wait_for_admitted_then_removed};
use support::fake_executor::{
    FakeEvent, FakeExecutor, FakeGuestConfig, FakeInstantiateBarrier, FakePhase,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_before_allocation_publishes_nothing_and_needs_no_close() {
    let root = Context::new();
    let mut observed = residency::observe_residency(&root);
    let executor = FakeExecutor::new();
    let gate = executor.block_next_instantiate(FakeInstantiateBarrier::BeforeAllocation);
    let spawn = tokio::spawn(spawn_guest(
        root.clone(),
        executor.clone(),
        "fixture/cancel-before-allocation",
        31,
    ));

    gate.wait_entered().await;
    spawn.abort();
    assert!(spawn.await.unwrap_err().is_cancelled());
    wait_for_admitted_then_removed(&mut observed).await;

    assert_empty_runtime(&root);
    assert_eq!(
        executor.snapshot().events,
        [
            event(FakePhase::Prepare, None),
            event(FakePhase::InstantiateWait, None),
        ]
    );
    assert_eq!(executor.snapshot().live_instances, 0);
    assert_eq!(executor.snapshot().closed_instances, 0);
    println!(
        "stage=instantiate-before-allocation terminal=zero publication=none cancel=zero close=zero"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_after_allocation_before_delivery_releases_exactly_once() {
    let root = Context::new();
    let mut observed = residency::observe_residency(&root);
    let executor = FakeExecutor::new();
    let gate = executor.block_next_instantiate(FakeInstantiateBarrier::AfterAllocation);
    let spawn = tokio::spawn(spawn_guest(
        root.clone(),
        executor.clone(),
        "fixture/cancel-after-allocation",
        41,
    ));

    gate.wait_entered().await;
    assert_eq!(executor.snapshot().live_instances, 1);
    spawn.abort();
    assert!(spawn.await.unwrap_err().is_cancelled());
    wait_for_admitted_then_removed(&mut observed).await;

    assert_empty_runtime(&root);
    assert_eq!(
        executor.snapshot().events,
        [
            event_for(
                "fixture/cancel-after-allocation",
                41,
                FakePhase::Prepare,
                None
            ),
            event_for(
                "fixture/cancel-after-allocation",
                41,
                FakePhase::Instantiate,
                Some(1),
            ),
            event_for(
                "fixture/cancel-after-allocation",
                41,
                FakePhase::InstantiateWait,
                Some(1),
            ),
            event_for(
                "fixture/cancel-after-allocation",
                41,
                FakePhase::CancelBeforeDelivery,
                Some(1),
            ),
        ]
    );
    assert_eq!(executor.snapshot().live_instances, 0);
    assert_eq!(executor.snapshot().closed_instances, 0);
    assert_eq!(executor.snapshot().cancelled_instances, 1);

    let healthy = spawn_guest(
        root.clone(),
        executor.clone(),
        "fixture/healthy-after-cancel",
        42,
    )
    .await
    .unwrap();
    assert_eq!(executor.snapshot().live_instances, 1);
    healthy.dispose().await.unwrap();
    assert_empty_runtime(&root);
    assert_eq!(executor.snapshot().live_instances, 0);
    assert_eq!(executor.snapshot().closed_instances, 1);
    assert_eq!(executor.snapshot().cancelled_instances, 1);
    println!("stage=instantiate terminal=zero cancel=once close=zero");
}

async fn spawn_guest(
    root: Context,
    executor: std::sync::Arc<FakeExecutor>,
    guest: &str,
    payload: u64,
) -> Result<cordis_core::FiberHandle, cordis_core::lifecycle::SpawnError> {
    let plugin = ForeignPlugin::new("test/pre-delivery-cancellation", executor);
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: guest.into(),
            payload,
        },
    )
    .unwrap();
    root.spawn(PreparedPlugin::from_input(plugin, definition))
        .await
}

fn event(phase: FakePhase, generation: Option<usize>) -> FakeEvent {
    event_for("fixture/cancel-before-allocation", 31, phase, generation)
}

fn event_for(guest: &str, payload: u64, phase: FakePhase, generation: Option<usize>) -> FakeEvent {
    FakeEvent {
        phase,
        guest: guest.into(),
        generation,
        payload,
    }
}
