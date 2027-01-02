//! Exact-generation foreign authority is revoked before lifecycle cleanup drains.

use crate::harness::{self, cordis_test};

use crate::race_barrier;
use cordis_core::__internal::{StaleForeignGeneration, capture_foreign_context};
use cordis_core::{Context, Plugin, PreparedChange, PreparedPlugin, Service};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
struct S;
impl Service for S {
    const NAME: &'static str = "race/service";
}
struct Fixture(Arc<Mutex<Option<Context>>>);
impl Plugin for Fixture {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        *self.0.lock() = Some(ctx);
        Ok(())
    }
}
async fn race(operation: &'static str) {
    let root = Context::new();
    let slot = Arc::new(Mutex::new(None));
    let fiber = root
        .spawn(PreparedPlugin::from_input(Fixture(slot.clone()), ()))
        .await
        .unwrap();
    let old = slot.lock().take().unwrap();
    let old_generation = capture_foreign_context(&old).unwrap();
    let (gate, mut control) = race_barrier::boundary("generation-drain");
    let cleaned = Arc::new(AtomicUsize::new(0));
    let count = cleaned.clone();
    old.effect(move || async move {
        gate.stop().await;
        count.fetch_add(1, Ordering::SeqCst);
    })
    .unwrap();
    let worker = tokio::spawn({
        let fiber = fiber.clone();
        async move {
            match operation {
                "update" => {
                    fiber
                        .update(PreparedChange::from_input::<Fixture>(()))
                        .await
                        .unwrap();
                    fiber
                }
                "restart" => {
                    fiber.restart().await.unwrap();
                    fiber
                }
                "dispose" => {
                    fiber.dispose().await.unwrap();
                    fiber
                }
                "era" => fiber
                    .era_swap(PreparedChange::from_input::<Fixture>(()))
                    .await
                    .unwrap(),
                _ => unreachable!(),
            }
        }
    });
    control.entered().await;
    assert!(!worker.is_finished());
    assert_eq!(cleaned.load(Ordering::SeqCst), 0);
    assert!(matches!(
        old_generation.provide_typed(Arc::new(S)),
        Err(StaleForeignGeneration)
    ));
    assert!(root.runtime_snapshot().services().is_empty());
    control.release();
    let replacement = worker.await.unwrap();
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    assert!(matches!(
        old_generation.provide_typed(Arc::new(S)),
        Err(StaleForeignGeneration)
    ));
    if operation != "dispose" {
        let fresh = slot.lock().take().unwrap();
        let _publication = fresh.provide(Arc::new(S)).unwrap();
        assert_eq!(root.runtime_snapshot().services().len(), 1);
    }
    replacement.dispose().await.unwrap();
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    assert!(
        root.runtime_snapshot()
            .fibers()
            .iter()
            .all(|f| f.role() != cordis_core::lifecycle::FiberRole::Ordinary)
    );
    let replacement_fact = if operation == "dispose" {
        "none"
    } else {
        "published"
    };
    println!(
        "operation={operation} stale=StaleForeignGeneration cleanup=1 replacement={replacement_fact} services=0 ordinary_fibers=0"
    );
}
cordis_test! {
    async fn update_rejects_late_generation_publication() {
        race("update").await;
    }
}
cordis_test! {
    async fn restart_rejects_late_generation_publication() {
        race("restart").await;
    }
}
cordis_test! {
    async fn dispose_rejects_late_generation_publication() {
        race("dispose").await;
    }
}
cordis_test! {
    async fn era_rejects_late_generation_publication() {
        race("era").await;
    }
}

#[test]
fn race_barrier_stop_blocking_signature_present() {
    let _ = race_barrier::Boundary::stop_blocking;
}
