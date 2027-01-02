use super::*;

cordis_test! {
    async fn cancelled_creation_keeps_rollback_order_and_terminal_barrier() {
        let ctx = Context::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let older_ran = Arc::new(AtomicU32::new(0));
        let newer_done = Arc::new(AtomicU32::new(0));
        let plugin = Scripted({
            let entered = entered.clone();
            let release = release.clone();
            let older_ran = older_ran.clone();
            let newer_done = newer_done.clone();
            move |ctx: Context| -> Result<(), ApplyBoom> {
                let older_ran = older_ran.clone();
                ctx.effect_sync(move || {
                    older_ran.fetch_add(1, Ordering::SeqCst);
                })
                .unwrap();
                let entered = entered.clone();
                let release = release.clone();
                let newer_done = newer_done.clone();
                ctx.effect(move || async move {
                    entered.notify_one();
                    release.notified().await;
                    newer_done.fetch_add(1, Ordering::SeqCst);
                })
                .unwrap();
                Err(ApplyBoom("rollback".to_owned()))
            }
        });
        let spawn = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.spawn(PreparedPlugin::from_input(plugin, ())).await }
        });
        entered.notified().await;
        spawn.abort();
        assert!(spawn.await.unwrap_err().is_cancelled());

        // The detached creation guard must join the cleanup already claimed by
        // the aborted drain before it can run the older cleanup or unlink.
        let premature = bounded(200, async {
            loop {
                if older_ran.load(Ordering::SeqCst) != 0 || ordinary_fiber_count(&ctx) == 0 {
                    return true;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or(false);
        release.notify_one();
        bounded(2000, async {
            loop {
                if newer_done.load(Ordering::SeqCst) == 1
                    && older_ran.load(Ordering::SeqCst) == 1
                    && ordinary_fiber_count(&ctx) == 0
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("rollback completed after release");
        assert!(
            !premature,
            "rollback ran an older cleanup or unlinked before the claimed cleanup finished"
        );
    }
}

/// Drive one poll of a future whose pending state the test then abandons
/// (off-runtime spawn-future drop below).
fn poll_once<F: Future>(fut: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
    let mut task_cx = std::task::Context::from_waker(std::task::Waker::noop());
    fut.poll(&mut task_cx)
}

#[test]
fn off_runtime_cancellation_drives_the_rollback_under_a_runtime() {
    // The creation guard's off-runtime arm must give the teardown a Tokio
    // runtime: a cleanup that legitimately spawns onto Tokio would panic
    // inside a runtime-less block_on — a framework-induced failure of
    // user code, breaking the postcommit-completion law (ADR 0029).
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));

    let ctx = Context::new();
    let plugin = Scripted(move |ctx: Context| -> Result<(), ApplyBoom> {
        let entered_tx = entered_tx.clone();
        let done_tx = done_tx.clone();
        let release_rx = release_rx.clone();
        ctx.effect(move || {
            let release_rx = release_rx.lock().take().expect("armed once");
            async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                // the proof a Tokio runtime is current off-runtime: spawn
                // and join on it (panics inside a runtime-less block_on)
                tokio::spawn(async move {}).await.unwrap();
                let _ = done_tx.send(());
            }
        })
        .map_err(|e| ApplyBoom(e.to_string()))?;
        Err(ApplyBoom("apply boom".to_owned()))
    });
    let mut spawn = Box::pin(ctx.spawn(PreparedPlugin::from_input(plugin, ())));
    assert!(
        poll_once(spawn.as_mut()).is_pending(),
        "parked inside the rollback's blocking cleanup"
    );
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the cleanup started on the framework's own thread");

    // dropped off-runtime: the guard drives the teardown on a dedicated
    // thread carrying its own runtime
    drop(spawn);
    release_tx.send(()).unwrap();
    done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the Tokio-touching cleanup completed, not panicked");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while ordinary_fiber_count(&ctx) != 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the fiber was unlinked framework-side"
        );
        std::thread::yield_now();
    }
}
