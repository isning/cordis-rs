use super::*;

#[test]
fn detached_work_transfers_to_fallback_when_origin_multi_thread_runtime_shuts_down() {
    run_serialized_runtime_test(
        "detached_work_transfers_to_fallback_when_origin_multi_thread_runtime_shuts_down",
        || {
            let origin_rt = make_mt_runtime("ephemeral-origin-mt");
            let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);

            {
                let _enter = origin_rt.enter();
                detach_completion(async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    let worker = std::thread::current()
                        .name()
                        .unwrap_or("<unnamed>")
                        .to_owned();
                    let _ = finished_tx.send(worker);
                });
            }

            entered_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("detached task polled to Pending on origin multi-thread runtime");
            // Shut down the origin multi-thread runtime immediately; DetachedWork::drop
            // must transfer the pending future onto the completion fallback runtime.
            drop(origin_rt);
            let _ = release_tx.send(());

            let completion_worker = finished_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("transferred DetachedWork must finish on fallback completion runtime");
            assert!(
                completion_worker.starts_with("cordis-completion"),
                "expected completion on cordis-completion worker, got {completion_worker:?}"
            );
        },
    );
}

#[test]
fn splitmix64_contention_matches_reference_quota_and_saturating_sum() {
    const THREADS: usize = 4;
    const OPS_PER_THREAD: usize = 512;
    const QUOTA_LIMIT: usize = 777;

    let quota = Arc::new(AtomicUsize::new(0));
    let sat_sum = Arc::new(AtomicU64::new(u64::MAX - 50_000));
    let barrier = Arc::new(Barrier::new(THREADS));

    let mut handles = Vec::with_capacity(THREADS);
    let mut reference_deltas = Vec::with_capacity(THREADS * OPS_PER_THREAD);

    for tid in 0..THREADS {
        let mut rng = SplitMix64::new(0xC02D_1501_u64 ^ (tid as u64 * 0x9E37));
        let mut thread_deltas = Vec::with_capacity(OPS_PER_THREAD);
        for _ in 0..OPS_PER_THREAD {
            let d = (rng.next_u64() % 64) + 1;
            thread_deltas.push(d);
            reference_deltas.push(d);
        }

        let quota = Arc::clone(&quota);
        let sat_sum = Arc::clone(&sat_sum);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut admitted = 0usize;
            for delta in thread_deltas {
                if fetch_increment_below_usize(&quota, QUOTA_LIMIT).is_some() {
                    admitted += 1;
                }
                let _ = fetch_saturating_add_u64(&sat_sum, delta);
            }
            admitted
        }));
    }

    let total_admitted: usize = handles
        .into_iter()
        .map(|h| h.join().expect("CAS worker panicked"))
        .sum();
    let expected_sat = reference_deltas
        .into_iter()
        .fold(u64::MAX - 50_000, u64::saturating_add);

    assert_eq!(total_admitted, QUOTA_LIMIT);
    assert_eq!(quota.load(Ordering::SeqCst), QUOTA_LIMIT);
    assert_eq!(sat_sum.load(Ordering::SeqCst), expected_sat);
}
