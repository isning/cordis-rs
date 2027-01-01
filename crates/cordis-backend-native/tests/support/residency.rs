use cordis_core::Context;
use cordis_core::event::observer_sync;
use cordis_core::lifecycle::{FiberId, FiberRole};
use cordis_core::observation::{ResidencyChange, RuntimeObservation};
use std::convert::Infallible;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

pub(crate) fn observe_residency(root: &Context) -> UnboundedReceiver<(ResidencyChange, FiberId)> {
    let (observations, observed) = unbounded_channel();
    root.observe_runtime(observer_sync(move |_, record| {
        if let RuntimeObservation::FiberResidency { change, fiber, .. } = record {
            let _ = observations.send((change, fiber.id().clone()));
        }
        Ok::<_, Infallible>(())
    }))
    .unwrap();
    observed
}

pub(crate) async fn wait_for_admitted_then_removed(
    observed: &mut UnboundedReceiver<(ResidencyChange, FiberId)>,
) {
    let mut admitted = Vec::new();
    let mut removed = Vec::new();
    loop {
        let (change, fiber) = observed.recv().await.unwrap();
        let matching = match change {
            ResidencyChange::Admitted => {
                let matching = removed.contains(&fiber);
                admitted.push(fiber);
                matching
            }
            ResidencyChange::Removed => {
                let matching = admitted.contains(&fiber);
                removed.push(fiber);
                matching
            }
        };
        if matching {
            return;
        }
    }
}

pub(crate) fn assert_empty_runtime(root: &Context) {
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
