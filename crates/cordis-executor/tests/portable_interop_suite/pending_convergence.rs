//! A foreign guest follows the ordinary Cordis Service dependency lifecycle.

use crate::harness;
use crate::support;

use cordis_core::{Context, FiberState, InjectSpec, Plugin, PreparedPlugin, Service};
use cordis_executor::ForeignPlugin;
use std::sync::Arc;
use support::fake_executor::{FakeEvent, FakeExecutor, FakeGuestConfig, FakePhase, FakeSnapshot};

struct RequiredGate;

impl Service for RequiredGate {
    const NAME: &'static str = "test/fake-required-gate";
}

harness::cordis_test! {
async fn required_service_drives_pending_active_pending_and_a_fresh_generation() {
    let executor = FakeExecutor::new();
    let plugin = ForeignPlugin::new("test/fake-dependent", executor.clone())
        .with_inject(InjectSpec::none().require(RequiredGate::NAME));
    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: "fixture/dependent-guest".into(),
            payload: 8,
        },
    )
    .expect("fake definition preparation succeeds");
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .expect("missing dependency creates a resident Pending Fiber");

    assert_eq!(fiber.state(), FiberState::Pending);
    assert_eq!(fiber.ready().await.unwrap(), FiberState::Pending);
    assert_eq!(
        executor.snapshot(),
        snapshot(vec![event(FakePhase::Prepare, None)], 0, 0)
    );

    let first = root.provide(Arc::new(RequiredGate)).unwrap();
    assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
    assert_eq!(
        executor.snapshot(),
        snapshot(
            vec![
                event(FakePhase::Prepare, None),
                event(FakePhase::Instantiate, Some(1)),
                event(FakePhase::Activate, Some(1)),
            ],
            1,
            0,
        )
    );

    first.remove().unwrap();
    assert_eq!(fiber.ready().await.unwrap(), FiberState::Pending);
    assert_eq!(
        executor.snapshot(),
        snapshot(
            vec![
                event(FakePhase::Prepare, None),
                event(FakePhase::Instantiate, Some(1)),
                event(FakePhase::Activate, Some(1)),
                event(FakePhase::Close, Some(1)),
            ],
            0,
            1,
        )
    );

    let second = root.provide(Arc::new(RequiredGate)).unwrap();
    assert_eq!(fiber.ready().await.unwrap(), FiberState::Active);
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

    fiber.dispose().await.unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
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
    second.remove().unwrap();
}
}

fn event(phase: FakePhase, generation: Option<usize>) -> FakeEvent {
    FakeEvent {
        phase,
        guest: "fixture/dependent-guest".into(),
        generation,
        payload: 8,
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
