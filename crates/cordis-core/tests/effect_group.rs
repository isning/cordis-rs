//! Public behavior of generation-owned cleanup groups.

use cordis_core::effect_group::{EffectGroup, EffectGroupRegistrationError, EffectGroupStrategy};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[tokio::test]
async fn sequential_lifo_waits_for_each_child_and_attempts_every_failure() {
    let context = Context::new();
    let group = context
        .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
        .expect("the active root admits one cleanup group");
    let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let (release_last, wait_last) = tokio::sync::oneshot::channel();

    group
        .effect({
            let events = events.clone();
            move || async move {
                events.send("one:start").unwrap();
                events.send("one:end").unwrap();
                Err(io::Error::other("one failed"))
            }
        })
        .unwrap();
    group
        .effect({
            let events = events.clone();
            move || async move {
                events.send("two:start").unwrap();
                events.send("two:end").unwrap();
                Err(io::Error::other("two failed"))
            }
        })
        .unwrap();
    group
        .effect({
            let events = events.clone();
            move || async move {
                events.send("three:start").unwrap();
                wait_last.await.expect("test releases the newest cleanup");
                events.send("three:end").unwrap();
                Ok::<(), io::Error>(())
            }
        })
        .unwrap();

    let closer = tokio::spawn({
        let group = group.clone();
        async move { group.close().await }
    });

    assert_eq!(observed.recv().await, Some("three:start"));
    assert!(
        observed.try_recv().is_err(),
        "the next cleanup must not start early"
    );
    release_last.send(()).unwrap();

    let mut trace = vec!["three:start"];
    while trace.len() != 6 {
        trace.push(observed.recv().await.expect("all cleanups are attempted"));
    }
    assert_eq!(
        trace,
        [
            "three:start",
            "three:end",
            "two:start",
            "two:end",
            "one:start",
            "one:end",
        ]
    );

    let report = closer.await.unwrap();
    assert_eq!(
        report
            .failures()
            .iter()
            .map(|failure| failure.diagnostic())
            .collect::<Vec<_>>(),
        ["two failed", "one failed"]
    );
    assert!(matches!(
        group.effect(|| async { Ok::<(), io::Error>(()) }),
        Err(EffectGroupRegistrationError::Closed)
    ));
}

struct OwnsGroup {
    group: Arc<Mutex<Option<EffectGroup>>>,
    cleanup: tokio::sync::mpsc::UnboundedSender<&'static str>,
}

impl Plugin for OwnsGroup {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, _: &()) -> Result<(), Infallible> {
        let group = ctx
            .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
            .expect("the applying generation admits one cleanup group");
        let cleanup = self.cleanup.clone();
        group
            .effect(move || async move {
                cleanup.send("generation cleanup").unwrap();
            })
            .unwrap();
        *self.group.lock() = Some(group);
        Ok(())
    }
}

#[tokio::test]
async fn owning_generation_disposal_drains_and_closes_the_group() {
    let root = Context::new();
    let group = Arc::new(Mutex::new(None));
    let (cleanup, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let fiber = root
        .spawn(PreparedPlugin::from_input(
            OwnsGroup {
                group: group.clone(),
                cleanup,
            },
            (),
        ))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let group = group
        .lock()
        .clone()
        .expect("the plugin published its generation-owned group");

    fiber.dispose().await.unwrap();

    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(observed.recv().await, Some("generation cleanup"));
    assert!(group.close().await.failures().is_empty());
    assert!(matches!(
        group.effect(|| async {}),
        Err(EffectGroupRegistrationError::Closed)
    ));
}

#[tokio::test]
async fn reverse_start_concurrent_join_starts_all_then_waits_for_every_child() {
    let context = Context::new();
    let group = context
        .experimental_effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
        .unwrap();
    let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let (release_one, wait_one) = tokio::sync::oneshot::channel();
    let (release_two, wait_two) = tokio::sync::oneshot::channel();
    let (release_three, wait_three) = tokio::sync::oneshot::channel();

    for (name, wait, fail) in [
        ("one", wait_one, true),
        ("two", wait_two, true),
        ("three", wait_three, false),
    ] {
        let events = events.clone();
        group
            .effect(move || async move {
                events.send((name, "start")).unwrap();
                wait.await.unwrap();
                events.send((name, "end")).unwrap();
                if fail {
                    Err(io::Error::other(format!("{name} failed")))
                } else {
                    Ok(())
                }
            })
            .unwrap();
    }

    let closer = tokio::spawn({
        let group = group.clone();
        async move { group.close().await }
    });
    let mut starts = Vec::new();
    while starts.len() != 3 {
        starts.push(
            tokio::time::timeout(Duration::from_secs(1), observed.recv())
                .await
                .expect("all cleanups start without waiting for an older cleanup")
                .unwrap(),
        );
    }
    assert_eq!(
        starts,
        [("three", "start"), ("two", "start"), ("one", "start")]
    );

    release_one.send(()).unwrap();
    release_three.send(()).unwrap();
    tokio::task::yield_now().await;
    assert!(
        !closer.is_finished(),
        "the terminal barrier waits for every child"
    );
    release_two.send(()).unwrap();

    let report = closer.await.unwrap();
    assert_eq!(
        report
            .failures()
            .iter()
            .map(|failure| failure.diagnostic())
            .collect::<Vec<_>>(),
        ["two failed", "one failed"]
    );
}

#[tokio::test]
async fn exact_child_claim_disarms_only_before_the_core_drain_claims_it() {
    for strategy in [
        EffectGroupStrategy::SequentialLifo,
        EffectGroupStrategy::ReverseStartConcurrentJoin,
    ] {
        verify_manual_child_claim(strategy).await;
    }
}

async fn verify_manual_child_claim(strategy: EffectGroupStrategy) {
    let context = Context::new();
    let group = context.experimental_effect_group(strategy).unwrap();
    let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();

    let manual = group
        .register_effect({
            let events = events.clone();
            move || async move {
                events.send("unexpected-drain").unwrap();
            }
        })
        .unwrap();
    group
        .effect({
            let events = events.clone();
            move || async move {
                events.send("automatic").unwrap();
            }
        })
        .unwrap();

    assert!(manual.disarm());
    assert!(group.close().await.failures().is_empty());
    assert_eq!(observed.recv().await, Some("automatic"));
    assert!(observed.try_recv().is_err());

    let claimed = context.experimental_effect_group(strategy).unwrap();
    let (entered, wait_entered) = tokio::sync::oneshot::channel();
    let (release, wait_release) = tokio::sync::oneshot::channel();
    let registration = claimed
        .register_effect(move || async move {
            entered.send(()).unwrap();
            wait_release.await.unwrap();
        })
        .unwrap();
    let closer = tokio::spawn({
        let claimed = claimed.clone();
        async move { claimed.close().await }
    });
    wait_entered.await.unwrap();
    assert!(!registration.disarm());
    release.send(()).unwrap();
    assert!(closer.await.unwrap().failures().is_empty());
}

#[tokio::test]
async fn concurrent_and_repeated_close_share_one_terminal_drain() {
    let context = Context::new();
    let group = context
        .experimental_effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
        .unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    let (entered, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let (release, wait_release) = tokio::sync::oneshot::channel();
    group
        .effect({
            let runs = Arc::clone(&runs);
            move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                entered.send(()).unwrap();
                wait_release.await.unwrap();
            }
        })
        .unwrap();

    let first = tokio::spawn({
        let group = group.clone();
        async move { group.close().await }
    });
    let second = tokio::spawn({
        let group = group.clone();
        async move { group.close().await }
    });
    observed.recv().await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(observed.try_recv().is_err());
    release.send(()).unwrap();

    let (first, second) = tokio::join!(first, second);
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first, second);
    assert_eq!(group.close().await, first);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "experimental-foreign")]
#[tokio::test]
async fn effect_group_close_drains_when_owning_root_context_was_dropped_first() {
    let cleaned = Arc::new(AtomicUsize::new(0));
    let group = {
        let root = Context::new();
        let group = root
            .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
            .expect("create effect group");
        let cleaned_cb = Arc::clone(&cleaned);
        group
            .effect(move || {
                let cleaned_cb = Arc::clone(&cleaned_cb);
                async move {
                    cleaned_cb.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), Infallible>(())
                }
            })
            .expect("register cleanup in group");
        group
    };

    let report = tokio::time::timeout(Duration::from_secs(2), group.close())
        .await
        .expect("EffectGroup::close must not deadlock after root drop");
    assert!(
        report.failures().is_empty(),
        "expected clean drain report: {report:?}"
    );
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
}
