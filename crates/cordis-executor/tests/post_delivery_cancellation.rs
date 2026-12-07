//! Caller cancellation after instance delivery cannot stop terminal cleanup.

mod support;

use cordis_core::event::observer_sync;
use cordis_core::lifecycle::{FiberId, FiberRole};
use cordis_core::observation::{ResidencyChange, RuntimeObservation};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use std::convert::Infallible;
use support::fake_executor::{FakeEvent, FakeExecutor, FakeGuestConfig, FakePhase};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_cancellation_after_delivery_still_closes_once_and_unlinks() {
    let root = Context::new();
    let (observations, mut observed) = tokio::sync::mpsc::unbounded_channel();
    root.observe_runtime(observer_sync(move |_, record| {
        if let RuntimeObservation::FiberResidency { change, fiber, .. } = record {
            observations.send((change, fiber.id().clone())).unwrap();
        }
        Ok::<_, Infallible>(())
    }))
    .unwrap();
    let executor = FakeExecutor::new();
    let gate = executor.block_next_activate();
    let spawn = tokio::spawn(spawn_guest(
        root.clone(),
        executor.clone(),
        "fixture/cancel-after-delivery",
        51,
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
                "fixture/cancel-after-delivery",
                51,
                FakePhase::Prepare,
                None,
            ),
            event_for(
                "fixture/cancel-after-delivery",
                51,
                FakePhase::Instantiate,
                Some(1),
            ),
            event_for(
                "fixture/cancel-after-delivery",
                51,
                FakePhase::Activate,
                Some(1),
            ),
            event_for(
                "fixture/cancel-after-delivery",
                51,
                FakePhase::Close,
                Some(1),
            ),
        ]
    );
    assert_eq!(executor.snapshot().live_instances, 0);
    assert_eq!(executor.snapshot().closed_instances, 1);
    assert_eq!(executor.snapshot().cancelled_instances, 0);

    let healthy = spawn_guest(
        root.clone(),
        executor.clone(),
        "fixture/healthy-after-delivery-cancel",
        52,
    )
    .await
    .unwrap();
    assert_eq!(healthy.state(), FiberState::Active);
    healthy.dispose().await.unwrap();
    assert_eq!(healthy.state(), FiberState::Disposed);
    assert_empty_runtime(&root);
    assert_eq!(executor.snapshot().live_instances, 0);
    assert_eq!(executor.snapshot().closed_instances, 2);
    assert_eq!(executor.snapshot().cancelled_instances, 0);
    println!("stage=apply terminal=zero cancel=zero close=once");
}

async fn spawn_guest(
    root: Context,
    executor: std::sync::Arc<FakeExecutor>,
    guest: &str,
    payload: u64,
) -> Result<cordis_core::FiberHandle, cordis_core::lifecycle::SpawnError> {
    let plugin = ForeignPlugin::new("test/post-delivery-cancellation", executor);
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

async fn wait_for_admitted_then_removed(
    observed: &mut tokio::sync::mpsc::UnboundedReceiver<(ResidencyChange, FiberId)>,
) {
    let mut admitted = Vec::new();
    let mut removed = Vec::new();
    loop {
        let (change, fiber) = observed.recv().await.unwrap();
        match change {
            ResidencyChange::Admitted => admitted.push(fiber),
            ResidencyChange::Removed => removed.push(fiber),
        }
        if admitted
            .iter()
            .any(|admitted| removed.iter().any(|removed| removed == admitted))
        {
            break;
        }
    }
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
    );
    assert!(snapshot.services().is_empty());
}

fn event_for(guest: &str, payload: u64, phase: FakePhase, generation: Option<usize>) -> FakeEvent {
    FakeEvent {
        phase,
        guest: guest.into(),
        generation,
        payload,
    }
}
