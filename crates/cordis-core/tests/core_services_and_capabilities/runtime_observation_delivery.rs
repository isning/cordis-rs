//! Issue 43 evidence for detached protocol-first Runtime observation delivery.

use crate::harness;

use crate::common;

use cordis_core::event::{Event, observer, observer_sync};
use cordis_core::observation::RuntimeObservation;
use cordis_core::{Context, Plugin, PreparedPlugin, Routing};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn prepared<P>(plugin: P) -> PreparedPlugin
where
    P: Plugin<Config = (), Input = (), PrepareError = Infallible>,
{
    PreparedPlugin::from_input(plugin, ())
}

struct Plain;
impl Plugin for Plain {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, _ctx: Context, _: &()) -> Result<(), Infallible> {
        Ok(())
    }
}

struct Registering {
    hits: Arc<AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
}
impl Plugin for Registering {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;
    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }
    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let hits = self.hits.clone();
        let notify = self.notify.clone();
        ctx.observe_runtime(observer(
            move |_registration: Context, record: RuntimeObservation| {
                let hits = hits.clone();
                let notify = notify.clone();
                async move {
                    if matches!(
                        record,
                        RuntimeObservation::DispatchCompleted {
                            ref event,
                            ..
                        } if event == Tick::NAME
                    ) {
                        hits.fetch_add(1, Ordering::SeqCst);
                        notify.notify_waiters();
                    }
                    Ok::<_, Infallible>(())
                }
            },
        ))
        .unwrap();
        Ok(())
    }
}

struct Tick;
impl Event for Tick {
    const NAME: &'static str = "issue43-tick";
    type Args = ();
    type Output = ();
}

harness::cordis_test! {
    async fn missing_executor_drops_delivery_without_changing_listener_truth() {
        static CLOSED_HANDLE: Mutex<Option<tokio::runtime::Handle>> = Mutex::new(None);
        let Some(closed_handle) = CLOSED_HANDLE.lock().take() else {
            *CLOSED_HANDLE.lock() = Some(tokio::runtime::Handle::current());
            return;
        };

        let ctx = Context::with_config(cordis_core::RootConfig::default().with_runtime(closed_handle));
        let hits = Arc::new(AtomicUsize::new(0));
        let observed = hits.clone();
        ctx.observe_runtime(observer(move |_: Context, _: RuntimeObservation| {
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(())
            }
        }))
        .unwrap();
        let listener_runs = Arc::new(AtomicUsize::new(0));
        let ran = Arc::clone(&listener_runs);
        let registration = ctx
            .on::<Tick, _>(observer_sync(move |_: Context, _: ()| {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Infallible>(())
            }))
            .unwrap();
        ctx.emit::<Tick>(Routing::Unscoped, ()).await.unwrap();
        assert_eq!(listener_runs.load(Ordering::SeqCst), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(registration.remove());
        ctx.emit::<Tick>(Routing::Unscoped, ()).await.unwrap();
        assert_eq!(listener_runs.load(Ordering::SeqCst), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}

harness::cordis_test! {
async fn blocked_observers_run_in_parallel_without_delaying_source_and_keep_attribution() {
    let ctx = Context::new();
    let release = Arc::new(tokio::sync::Notify::new());
    let active = Arc::new(AtomicUsize::new(0));
    let maximum = Arc::new(AtomicUsize::new(0));
    let attributed = Arc::new(Mutex::new(None));
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();

    let r = release.clone();
    let a = active.clone();
    let m = maximum.clone();
    let attribution = attributed.clone();
    let entered = entered_tx.clone();
    ctx.observe_runtime(observer(
        move |registration: Context, record: RuntimeObservation| {
            let r = r.clone();
            let a = a.clone();
            let m = m.clone();
            let attribution = attribution.clone();
            let entered = entered.clone();
            async move {
                if matches!(
                    record,
                    RuntimeObservation::DispatchCompleted {
                        ref event,
                        ..
                    } if event == Tick::NAME
                ) {
                    *attribution.lock() = Some(registration.runtime_snapshot().fibers().len());
                    let current = a.fetch_add(1, Ordering::SeqCst) + 1;
                    m.fetch_max(current, Ordering::SeqCst);
                    entered
                        .send(())
                        .expect("blocked-observer sentinel is alive");
                    r.notified().await;
                    a.fetch_sub(1, Ordering::SeqCst);
                }
                Ok::<_, Infallible>(())
            }
        },
    ))
    .unwrap();

    let r = release.clone();
    let a = active.clone();
    let m = maximum.clone();
    let entered = entered_tx.clone();
    ctx.observe_runtime(observer(move |_: Context, record: RuntimeObservation| {
        let r = r.clone();
        let a = a.clone();
        let m = m.clone();
        let entered = entered.clone();
        async move {
            if matches!(
                record,
                RuntimeObservation::DispatchCompleted {
                    ref event,
                    ..
                } if event == Tick::NAME
            ) {
                let current = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(current, Ordering::SeqCst);
                entered
                    .send(())
                    .expect("blocked-observer sentinel is alive");
                r.notified().await;
                a.fetch_sub(1, Ordering::SeqCst);
            }
            Ok::<_, Infallible>(())
        }
    }))
    .unwrap();

    let source_ctx = ctx.clone();
    let source = tokio::spawn(async move {
        source_ctx
            .emit::<Tick>(Routing::Unscoped, ())
            .await
            .unwrap();
    });
    drop(entered_tx);
    common::bounded(5_000, async {
        entered_rx.recv().await.expect("first observer entered");
        entered_rx.recv().await.expect("second observer entered");
    })
    .await
    .expect("both blocked observers must enter deterministically");
    common::bounded(5_000, source)
        .await
        .expect("source completion must not await observer work")
        .unwrap();
    ctx.observe_runtime(observer_sync(|_, _| Ok::<_, Infallible>(())))
        .expect("observer bookkeeping remains available while callbacks are blocked");
    assert_eq!(
        maximum.load(Ordering::SeqCst),
        2,
        "both observer tasks must enter before either blocker is released"
    );
    assert!(attributed.lock().is_some());
    release.notify_waiters();
}

async fn failing_and_panicking_observers_do_not_veto_and_later_observers_are_attempted() {
    let ctx = Context::new();
    let (delivered, mut received) = tokio::sync::mpsc::unbounded_channel();
    ctx.observe_runtime(observer(|_: Context, _: RuntimeObservation| async {
        Err::<(), _>(std::io::Error::other("observer failure"))
    }))
    .unwrap();
    ctx.observe_runtime(observer(|_: Context, _: RuntimeObservation| async {
        if std::hint::black_box(true) { panic!("observer panic"); }
        Ok::<(), Infallible>(())
    }))
    .unwrap();
    ctx.observe_runtime(observer(move |_: Context, _: RuntimeObservation| {
        let delivered = delivered.clone();
        async move {
            let _ = delivered.send(());
            Ok::<_, Infallible>(())
        }
    }))
    .unwrap();
    let fiber_handle = ctx.spawn(prepared(Plain)).await.unwrap();
    common::bounded(5_000, received.recv())
        .await
        .unwrap()
        .unwrap();
    fiber_handle.dispose().await.unwrap();
}

async fn registering_generation_close_stops_future_delivery() {
    let ctx = Context::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());
    let owner = ctx
        .with_child_scope()
        .spawn(prepared(Registering {
            hits: hits.clone(),
            notify: notify.clone(),
        }))
        .await
        .unwrap();
    let notified = notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    ctx.emit::<Tick>(Routing::Unscoped, ()).await.unwrap();
    common::bounded(5_000, notified).await.unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "child-scope subscription is Runtime-wide"
    );
    owner.dispose().await.unwrap();
    ctx.emit::<Tick>(Routing::Unscoped, ()).await.unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
}

struct ReentrantObserverCapture {
    root: Context,
    reentered: Arc<AtomicUsize>,
}

impl Drop for ReentrantObserverCapture {
    fn drop(&mut self) {
        self.root
            .observe_runtime(observer_sync(|_, _| Ok::<_, Infallible>(())))
            .expect("root remains open while an observer capture is destroyed");
        self.reentered.fetch_add(1, Ordering::SeqCst);
    }
}

struct DropObserverCapture {
    root: Context,
    reentered: Arc<AtomicUsize>,
}

impl Plugin for DropObserverCapture {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let capture = ReentrantObserverCapture {
            root: self.root.clone(),
            reentered: self.reentered.clone(),
        };
        ctx.observe_runtime(observer_sync(move |_, _| {
            let _keep_capture_alive = &capture;
            Ok::<_, Infallible>(())
        }))
        .unwrap();
        Ok(())
    }
}

harness::cordis_test! {
async fn observer_capture_destruction_can_reenter_observer_registration() {
    let root = Context::new();
    let reentered = Arc::new(AtomicUsize::new(0));
    let fiber_handle = root
        .spawn(prepared(DropObserverCapture {
            root: root.clone(),
            reentered: reentered.clone(),
        }))
        .await
        .unwrap();

    common::bounded(5_000, fiber_handle.dispose())
        .await
        .expect("observer capture destruction deadlocked")
        .unwrap();
    // Observer delivery is detached and outside the terminal barrier: an
    // in-flight delivery task may hold the last callback clone past dispose,
    // so the capture's destruction is awaited rather than assumed.
    common::bounded(5_000, async {
        while reentered.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observer capture destruction deadlocked");
    assert_eq!(reentered.load(Ordering::SeqCst), 1);
}
}


harness::cordis_test! {
async fn unified_observation_event_field_table_covers_native_wire_and_prefix() {
    use cordis_core::event::{
        ListenerOptions, OpaqueWirePayload, WireBytes, WireCodecId, WireCodecMask,
    };
    use cordis_core::observation::ListenerChange;

    let ctx = Context::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    ctx.observe_runtime(observer_sync(move |_, obs: RuntimeObservation| {
        let _ = tx.send(obs);
        Ok::<_, Infallible>(())
    }))
    .unwrap();

    let codec = WireCodecId::from_bit(0x01).unwrap();
    let reg_native = ctx
        .on::<Tick, _>(observer_sync(|_, ()| Ok::<_, Infallible>(())))
        .unwrap();
    let reg_wire = ctx
        .on_wire_with(
            "obs/dynamic-wire",
            WireCodecMask::from_id(codec),
            observer_sync(|_, _: OpaqueWirePayload| Ok::<_, Infallible>(())),
            ListenerOptions::default(),
        )
        .unwrap();
    let reg_prefix = ctx
        .on_wire_prefix_with(
            "obs/prefix/",
            WireCodecMask::from_id(codec),
            |_, _, _| async { Ok::<_, Infallible>(None) },
            ListenerOptions::default(),
        )
        .unwrap();

    ctx.emit::<Tick>(Routing::Unscoped, ()).await.unwrap();
    ctx.emit_wire(
        "obs/dynamic-wire",
        Routing::Unscoped,
        OpaqueWirePayload {
            codec,
            bytes: WireBytes::Shared(Arc::from([1u8].as_slice())),
            origin_tag: None,
        },
    )
    .await
    .unwrap();
    ctx.emit_wire(
        "obs/prefix/leaf",
        Routing::Unscoped,
        OpaqueWirePayload {
            codec,
            bytes: WireBytes::Shared(Arc::from([2u8].as_slice())),
            origin_tag: None,
        },
    )
    .await
    .unwrap();

    assert!(reg_native.remove());
    assert!(reg_wire.remove());
    assert!(reg_prefix.remove());

    let expected_reg = [Tick::NAME, "obs/dynamic-wire", "obs/prefix/"];
    let expected_dispatch = [Tick::NAME, "obs/dynamic-wire", "obs/prefix/leaf"];

    let mut reg_seen = Vec::new();
    let mut unreg_seen = Vec::new();
    let mut disp_seen = Vec::new();

    common::bounded(5_000, async {
        while reg_seen.len() < 3 || unreg_seen.len() < 3 || disp_seen.len() < 3 {
            let obs = rx.recv().await.expect("observation channel open");
            match obs {
                RuntimeObservation::ListenerRegistration {
                    change: ListenerChange::Registered,
                    event,
                    ..
                } => reg_seen.push(event),
                RuntimeObservation::ListenerRegistration {
                    change: ListenerChange::Unregistered,
                    event,
                    ..
                } => unreg_seen.push(event),
                RuntimeObservation::DispatchCompleted { event, .. } => disp_seen.push(event),
                _ => {}
            }
        }
    })
    .await
    .expect("all observation event records delivered");

    for exp in expected_reg {
        assert!(reg_seen.iter().any(|e| e == exp), "missing Registered for {exp}");
        assert!(unreg_seen.iter().any(|e| e == exp), "missing Unregistered for {exp}");
    }
    for exp in expected_dispatch {
        assert!(disp_seen.iter().any(|e| e == exp), "missing DispatchCompleted for {exp}");
    }
}
}

harness::cordis_test! {
async fn panicking_observer_capture_drop_on_removal_is_contained_without_blocking_later_observers() {
    struct PanickingDropBomb(bool);
    impl Drop for PanickingDropBomb {
        fn drop(&mut self) {
            if self.0 {
                panic!("observer-capture-drop-panic");
            }
        }
    }

    struct PanickingObserverPlugin;
    impl Plugin for PanickingObserverPlugin {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;
        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }
        async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
            let bomb = PanickingDropBomb(true);
            ctx.observe_runtime(observer_sync(move |_, _| {
                let _hold = &bomb;
                Ok::<_, Infallible>(())
            }))
            .unwrap();
            Ok(())
        }
    }

    let root = Context::new();
    let warn_buf = Arc::new(
        cordis_core::logger::BufferExporter::new(16, cordis_core::Level::Warn).unwrap(),
    );
    let _exp_reg = root.add_exporter(warn_buf.clone()).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let doomed = root.spawn(prepared(PanickingObserverPlugin)).await.unwrap();

    root.observe_runtime(observer_sync(move |_, record: RuntimeObservation| {
        if matches!(
            record,
            RuntimeObservation::DispatchCompleted { ref event, .. } if event == Tick::NAME
        ) {
            let _ = tx.send(());
        }
        Ok::<_, Infallible>(())
    }))
    .unwrap();

    // Disposing `doomed` prunes its COW observer entry and drops `PanickingDropBomb` out-of-lock
    // inside `contained::contain`, which must neither panic `dispose()`, escape into `EffectGroup`
    // warn logging, nor poison the hub.
    doomed.dispose().await.unwrap();
    assert!(
        warn_buf.snapshot().is_empty(),
        "observer drop panic must be contained inside release_observer_snapshot without escaping into EffectGroup: {:?}",
        warn_buf.snapshot()
    );

    root.emit::<Tick>(Routing::Unscoped, ()).await.unwrap();
    common::bounded(5_000, rx.recv())
        .await
        .expect("subsequent observer still receives delivery after panicking Drop")
        .unwrap();
}
}

harness::cordis_test! {
async fn zero_observer_dispatch_fast_path_performs_zero_heap_allocations() {
    struct QuietTick;
    impl Event for QuietTick {
        const NAME: &'static str = "obs/zero-alloc-quiet-tick";
        type Args = ();
        type Output = ();
    }

    let ctx = Context::new();
    // Warm up empty-listener + empty-observer dispatch path once.
    ctx.emit::<QuietTick>(Routing::Unscoped, ()).await.unwrap();

    let mut fut = std::pin::pin!(ctx.emit::<QuietTick>(Routing::Unscoped, ()));
    let mut task_cx = std::task::Context::from_waker(std::task::Waker::noop());
    harness::CountingAlloc::assert_zero_allocs("empty ObservationHub::publish on emit", || {
        assert!(matches!(
            fut.as_mut().poll(&mut task_cx),
            std::task::Poll::Ready(Ok(()))
        ));
    });
}
}
