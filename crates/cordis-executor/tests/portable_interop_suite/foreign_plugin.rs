//! Public contract for a fake guest crossing the executor seam.

use crate::harness;
use crate::support;

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use support::fake_executor::{FakeEvent, FakeExecutor, FakeGuestConfig, FakePhase, FakeSnapshot};

harness::cordis_test! {
async fn fake_guest_reaches_active_and_closes_with_its_real_fiber() {
    let executor = FakeExecutor::new();
    let plugin = ForeignPlugin::new("test/fake-guest", executor.clone());

    let definition = Plugin::prepare(
        &plugin,
        FakeGuestConfig {
            guest: "fixture/first-guest".into(),
            payload: 42,
        },
    )
    .expect("fake definition preparation succeeds");
    assert_eq!(
        executor.snapshot(),
        FakeSnapshot {
            events: vec![event(FakePhase::Prepare, None)],
            live_instances: 0,
            closed_instances: 0,
            cancelled_instances: 0,
        }
    );

    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .expect("ordinary Cordis spawn succeeds");
    assert_eq!(fiber.name(), "test/fake-guest");
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot(),
        FakeSnapshot {
            events: vec![
                event(FakePhase::Prepare, None),
                event(FakePhase::Instantiate, Some(1)),
                event(FakePhase::Activate, Some(1)),
            ],
            live_instances: 1,
            closed_instances: 0,
            cancelled_instances: 0,
        }
    );

    fiber.dispose().await.expect("ordinary disposal succeeds");
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(
        executor.snapshot(),
        FakeSnapshot {
            events: vec![
                event(FakePhase::Prepare, None),
                event(FakePhase::Instantiate, Some(1)),
                event(FakePhase::Activate, Some(1)),
                event(FakePhase::Close, Some(1)),
            ],
            live_instances: 0,
            closed_instances: 1,
            cancelled_instances: 0,
        }
    );
}
}

fn event(phase: FakePhase, generation: Option<usize>) -> FakeEvent {
    FakeEvent {
        phase,
        guest: "fixture/first-guest".into(),
        generation,
        payload: 42,
    }
}
