//! Concurrent cleanup containment with a channel-controlled terminal boundary.
#![cfg(feature = "experimental-foreign")]
use cordis_core::Context;
use cordis_core::effect::EffectFailureKind;
use cordis_core::effect_group::EffectGroupStrategy;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn parked_error_panic_success_are_attempted_once() {
    let root = Context::new();
    let group = root
        .experimental_effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
        .unwrap();
    let counts = Arc::new(std::array::from_fn::<_, 4, _>(|_| AtomicUsize::new(0)));
    let (events, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let (release, parked) = tokio::sync::oneshot::channel();
    for id in 0..3 {
        let counts = counts.clone();
        let events = events.clone();
        group
            .effect(move || async move {
                counts[id].fetch_add(1, Ordering::SeqCst);
                events.send(id).unwrap();
                match id {
                    0 => Err(std::io::Error::other("t108 returned")),
                    1 => panic!("t108 panic"),
                    _ => Ok(()),
                }
            })
            .unwrap();
    }
    let c = counts.clone();
    group
        .effect(move || async move {
            c[3].fetch_add(1, Ordering::SeqCst);
            events.send(3).unwrap();
            parked.await.unwrap();
        })
        .unwrap();
    let (terminal, mut terminal_observed) = tokio::sync::oneshot::channel();
    let worker = tokio::spawn({
        let group = group.clone();
        async move {
            let report = group.close().await;
            let _ = terminal.send(());
            report
        }
    });
    let mut seen = Vec::new();
    for _ in 0..4 {
        seen.push(arrivals.recv().await.unwrap());
    }
    seen.sort();
    assert_eq!(seen, [0, 1, 2, 3], "T108 attempt-all");
    assert!(
        matches!(
            terminal_observed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "T108 terminal barrier"
    );
    release.send(()).unwrap();
    let report = worker.await.unwrap();
    let failures: Vec<_> = report
        .failures()
        .iter()
        .map(|f| (f.kind(), f.diagnostic()))
        .collect();
    assert_eq!(
        failures,
        [
            (EffectFailureKind::Panic, "t108 panic"),
            (EffectFailureKind::ReturnedError, "t108 returned")
        ],
        "T108 retained failures"
    );
    assert_eq!(group.close().await, report);
    assert!(counts.iter().all(|c| c.load(Ordering::SeqCst) == 1));
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    println!(
        "T108 attempts=1,1,1,1 failures=panic,error terminal=complete services=0 ordinary_fibers=0"
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_cleanup_retains_a_child_deadline_failure() {
    use std::{future::pending, time::Duration};

    let root = Context::new();
    let group = root
        .experimental_effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
        .unwrap();
    let (events, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    // Pending blocking work keeps Tokio from auto-advancing while the
    // separate framework runtime starts the cleanup children.
    let (release_clock, hold_clock) = tokio::sync::oneshot::channel::<()>();
    let (clock_held, waiting_for_clock) = tokio::sync::oneshot::channel();
    let clock_guard = tokio::task::spawn_blocking(move || {
        clock_held.send(()).unwrap();
        hold_clock.blocking_recv().unwrap();
    });
    waiting_for_clock.await.unwrap();
    let started_at = tokio::time::Instant::now();
    let counts = Arc::new(std::array::from_fn::<_, 3, _>(|_| AtomicUsize::new(0)));
    for id in 0..2 {
        let events = events.clone();
        let counts = counts.clone();
        group
            .effect(move || async move {
                counts[id].fetch_add(1, Ordering::SeqCst);
                events.send(id).unwrap();
                if id == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::other("cleanup refused"))
                }
            })
            .unwrap();
    }
    let deadline = Duration::from_secs(60);
    // Bind the timer to the paused test runtime before moving it to the
    // framework completion runtime that owns the committed cleanup.
    let timeout = tokio::time::timeout(deadline, pending::<()>());
    let counts_for_timeout = counts.clone();
    group
        .effect(move || async move {
            counts_for_timeout[2].fetch_add(1, Ordering::SeqCst);
            events.send(2).unwrap();
            timeout
                .await
                .map_err(|elapsed| std::io::Error::new(std::io::ErrorKind::TimedOut, elapsed))
        })
        .unwrap();

    let mut close = Box::pin(group.close());
    assert!(futures::poll!(close.as_mut()).is_pending());
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(arrivals.recv().await.unwrap());
    }
    seen.sort_unstable();
    assert_eq!(seen, [0, 1, 2]);
    assert!(futures::poll!(close.as_mut()).is_pending());
    assert_eq!(
        tokio::time::Instant::now(),
        started_at,
        "no automatic advance"
    );
    tokio::time::advance(deadline).await;
    release_clock.send(()).unwrap();
    clock_guard.await.unwrap();

    let report = close.await;
    let failures: Vec<_> = report
        .failures()
        .iter()
        .map(|f| (f.kind(), f.diagnostic()))
        .collect();
    assert_eq!(
        failures,
        [
            (EffectFailureKind::ReturnedError, "deadline has elapsed"),
            (EffectFailureKind::ReturnedError, "cleanup refused"),
        ]
    );
    assert!(counts.iter().all(|count| count.load(Ordering::SeqCst) == 1));
    assert_eq!(group.close().await, report);
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
}
