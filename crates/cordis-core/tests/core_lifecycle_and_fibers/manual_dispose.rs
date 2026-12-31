//! Deterministic manual Fiber disposal versus typed group drain.
use crate::harness::{self, cordis_test};

use cordis_core::lifecycle::FiberRole;
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
struct Cleanup {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    calls: Arc<AtomicUsize>,
}
impl Plugin for Cleanup {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let (entered, release, calls) = (
            self.entered.clone(),
            self.release.clone(),
            self.calls.clone(),
        );
        ctx.effect(move || async move {
            calls.fetch_add(1, Ordering::SeqCst);
            entered.notify_one();
            release.notified().await;
        })
        .unwrap();
        Ok(())
    }
}
async fn overlap(manual_first: bool) {
    let ctx = Context::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let handle = ctx
        .spawn(PreparedPlugin::from_input(
            Cleanup {
                entered: entered.clone(),
                release: release.clone(),
                calls: calls.clone(),
            },
            (),
        ))
        .await
        .unwrap();
    let mut manual = Box::pin(handle.dispose());
    let mut drain = Box::pin(ctx.remove_plugins::<Cleanup>());
    if manual_first {
        assert!(futures::poll!(manual.as_mut()).is_pending());
    } else {
        assert!(futures::poll!(drain.as_mut()).is_pending());
    }
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    if manual_first {
        assert!(futures::poll!(drain.as_mut()).is_pending());
    } else {
        assert!(futures::poll!(manual.as_mut()).is_pending());
    }
    let mut joiner = Box::pin(handle.dispose());
    assert!(
        futures::poll!(joiner.as_mut()).is_pending(),
        "negative control: a joiner cannot pass blocked cleanup"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(handle.state(), FiberState::Unloading);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        let (a, b, c) = futures::join!(manual, drain, joiner);
        a.unwrap();
        b.unwrap();
        c.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(handle.state(), FiberState::Disposed);
    assert_eq!(
        ctx.runtime_snapshot()
            .fibers()
            .iter()
            .filter(|f| f.role() == FiberRole::Ordinary)
            .count(),
        0
    );
    ctx.remove_plugins::<Cleanup>().await.unwrap();
    println!(
        "T107 order={} cleanup=1 ordinary_fibers=0 joiners=3",
        if manual_first { "manual" } else { "drain" }
    );
}
cordis_test! {
    async fn manual_claim_first() {
        overlap(true).await;
    }
}
cordis_test! {
    async fn drain_claim_first() {
        overlap(false).await;
    }
}
