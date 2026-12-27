//! Four-section contract suite for generation-owned `EffectGroup` synchronous
//! admission closure, Root-bound `RuntimeBinding` completion draining, LIFO /
//! reverse-start concurrent join strategies, `4 KiB` UTF-8 panic truncation,
//! and double-panicking payload destructor containment.

mod effect_group_parts;
#[path = "../../../tests/support/harness.rs"]
mod harness;

use cordis_core::effect::EffectFailureKind;
use cordis_core::effect_group::{EffectGroup, EffectGroupRegistrationError, EffectGroupStrategy};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use harness::{RaceBarrier, cordis_test};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

// ============================================================================
// 1. Runner & Rig — `EffectGroupModeCase` Perturbation & Aggregation Table
// ============================================================================

#[derive(Clone, Copy)]
enum ChildOutcomeSpec {
    Ok(&'static str),
    ReturnedErr {
        tag: &'static str,
        msg: &'static str,
    },
    PanicStr {
        tag: &'static str,
        msg: &'static str,
    },
    PanicOversizedUtf8 {
        tag: &'static str,
        ascii_prefix: usize,
        tail: &'static str,
    },
    PanicDoubleDrop {
        tag: &'static str,
    },
}

struct SecondaryDropBomb;

impl Drop for SecondaryDropBomb {
    fn drop(&mut self) {
        panic!("secondary drop boom");
    }
}

#[derive(Clone, Copy)]
struct ExpectedFailure {
    kind: EffectFailureKind,
    diagnostic_len: usize,
    diagnostic_prefix: &'static str,
}

struct EffectGroupModeCase {
    name: &'static str,
    strategy: EffectGroupStrategy,
    children: &'static [ChildOutcomeSpec],
    expect_sync_first_poll: bool,
    expected_starts_in_order: &'static [&'static str],
    expected_failures: &'static [ExpectedFailure],
}

async fn run_effect_group_mode_table(cases: &[EffectGroupModeCase]) {
    let mut failures = Vec::new();

    for case in cases {
        let context = Context::new();
        let group = context
            .experimental_effect_group(case.strategy)
            .expect("active root admits cleanup group");
        let starts = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        for spec in case.children {
            let starts = Arc::clone(&starts);
            let spec = *spec;
            group
                .effect(move || async move {
                    match spec {
                        ChildOutcomeSpec::Ok(tag) => {
                            starts.lock().push(tag);
                            tokio::task::yield_now().await;
                            Ok::<(), io::Error>(())
                        }
                        ChildOutcomeSpec::ReturnedErr { tag, msg } => {
                            starts.lock().push(tag);
                            tokio::task::yield_now().await;
                            Err(io::Error::other(msg))
                        }
                        ChildOutcomeSpec::PanicStr { tag, msg } => {
                            starts.lock().push(tag);
                            tokio::task::yield_now().await;
                            panic!("{msg}");
                        }
                        ChildOutcomeSpec::PanicOversizedUtf8 {
                            tag,
                            ascii_prefix,
                            tail,
                        } => {
                            starts.lock().push(tag);
                            tokio::task::yield_now().await;
                            let mut payload = "p".repeat(ascii_prefix);
                            payload.push_str(tail);
                            std::panic::panic_any(payload);
                        }
                        ChildOutcomeSpec::PanicDoubleDrop { tag } => {
                            starts.lock().push(tag);
                            tokio::task::yield_now().await;
                            std::panic::panic_any(SecondaryDropBomb);
                        }
                    }
                })
                .unwrap();
        }

        let report = if case.expect_sync_first_poll {
            let mut close_fut = pin!(group.close());
            match futures::poll!(&mut close_fut) {
                Poll::Ready(rep) => rep,
                Poll::Pending => {
                    failures.push(format!(
                        "[{}] empty group close() must complete synchronously on first poll without spawning",
                        case.name
                    ));
                    close_fut.await
                }
            }
        } else {
            group.close().await
        };

        let recorded_starts = starts.lock().clone();
        if recorded_starts.as_slice() != case.expected_starts_in_order {
            failures.push(format!(
                "[{}] expected starts {:?}, got {:?}",
                case.name, case.expected_starts_in_order, recorded_starts
            ));
        }

        if report.failures().len() != case.expected_failures.len() {
            failures.push(format!(
                "[{}] expected {} failures, got {}: {:?}",
                case.name,
                case.expected_failures.len(),
                report.failures().len(),
                report.failures()
            ));
            continue;
        }

        for (idx, (actual, expected)) in report
            .failures()
            .iter()
            .zip(case.expected_failures.iter())
            .enumerate()
        {
            if actual.kind() != expected.kind {
                failures.push(format!(
                    "[{} / failure #{idx}] expected kind {:?}, got {:?}",
                    case.name,
                    expected.kind,
                    actual.kind()
                ));
            }
            if actual.diagnostic().len() != expected.diagnostic_len {
                failures.push(format!(
                    "[{} / failure #{idx}] expected diagnostic len {}, got {}",
                    case.name,
                    expected.diagnostic_len,
                    actual.diagnostic().len()
                ));
            }
            if !actual.diagnostic().starts_with(expected.diagnostic_prefix) {
                failures.push(format!(
                    "[{} / failure #{idx}] diagnostic did not start with {:?}",
                    case.name, expected.diagnostic_prefix
                ));
            }
        }

        if !matches!(
            group.effect(|| async { Ok::<(), io::Error>(()) }),
            Err(EffectGroupRegistrationError::Closed)
        ) {
            failures.push(format!(
                "[{}] closed group must reject late registrations",
                case.name
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "EffectGroupModeCase failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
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

// ============================================================================
// 2. Positive & Single-Field Strategy Perturbation Table
// ============================================================================

const MODE_PERTURBATION_CASES: &[EffectGroupModeCase] = &[
    EffectGroupModeCase {
        name: "sequential_lifo_empty_completes_synchronously",
        strategy: EffectGroupStrategy::SequentialLifo,
        children: &[],
        expect_sync_first_poll: true,
        expected_starts_in_order: &[],
        expected_failures: &[],
    },
    EffectGroupModeCase {
        name: "reverse_start_concurrent_join_empty_completes_synchronously",
        strategy: EffectGroupStrategy::ReverseStartConcurrentJoin,
        children: &[],
        expect_sync_first_poll: true,
        expected_starts_in_order: &[],
        expected_failures: &[],
    },
    EffectGroupModeCase {
        name: "sequential_lifo_single_returned_failure_preserves_lifo_order",
        strategy: EffectGroupStrategy::SequentialLifo,
        children: &[
            ChildOutcomeSpec::Ok("first"),
            ChildOutcomeSpec::ReturnedErr {
                tag: "second",
                msg: "second io failure",
            },
            ChildOutcomeSpec::Ok("third"),
        ],
        expect_sync_first_poll: false,
        expected_starts_in_order: &["third", "second", "first"],
        expected_failures: &[ExpectedFailure {
            kind: EffectFailureKind::ReturnedError,
            diagnostic_len: 17,
            diagnostic_prefix: "second io failure",
        }],
    },
    EffectGroupModeCase {
        name: "sequential_lifo_multi_panic_and_4kib_utf8_truncation_aggregation",
        strategy: EffectGroupStrategy::SequentialLifo,
        children: &[
            ChildOutcomeSpec::PanicDoubleDrop { tag: "oldest" },
            ChildOutcomeSpec::ReturnedErr {
                tag: "middle-err",
                msg: "disk full",
            },
            ChildOutcomeSpec::PanicOversizedUtf8 {
                tag: "middle-huge",
                ascii_prefix: 4094,
                tail: "🦀_truncated_suffix",
            },
            ChildOutcomeSpec::PanicStr {
                tag: "newest",
                msg: "newest panic",
            },
        ],
        expect_sync_first_poll: false,
        expected_starts_in_order: &["newest", "middle-huge", "middle-err", "oldest"],
        expected_failures: &[
            ExpectedFailure {
                kind: EffectFailureKind::Panic,
                diagnostic_len: 12,
                diagnostic_prefix: "newest panic",
            },
            ExpectedFailure {
                kind: EffectFailureKind::Panic,
                diagnostic_len: 4094,
                diagnostic_prefix: "pppppppp",
            },
            ExpectedFailure {
                kind: EffectFailureKind::ReturnedError,
                diagnostic_len: 9,
                diagnostic_prefix: "disk full",
            },
            ExpectedFailure {
                kind: EffectFailureKind::Panic,
                diagnostic_len: 80,
                diagnostic_prefix: "non-string panic payload; panic payload destructor panicked: secondary drop boom",
            },
        ],
    },
    EffectGroupModeCase {
        name: "reverse_start_concurrent_join_multi_panic_and_error_aggregation",
        strategy: EffectGroupStrategy::ReverseStartConcurrentJoin,
        children: &[
            ChildOutcomeSpec::ReturnedErr {
                tag: "c1",
                msg: "c1 failed",
            },
            ChildOutcomeSpec::PanicOversizedUtf8 {
                tag: "c2",
                ascii_prefix: 4095,
                tail: "é_overflow",
            },
            ChildOutcomeSpec::Ok("c3"),
            ChildOutcomeSpec::PanicStr {
                tag: "c4",
                msg: "c4 boom",
            },
        ],
        expect_sync_first_poll: false,
        expected_starts_in_order: &["c4", "c3", "c2", "c1"],
        expected_failures: &[
            ExpectedFailure {
                kind: EffectFailureKind::Panic,
                diagnostic_len: 7,
                diagnostic_prefix: "c4 boom",
            },
            ExpectedFailure {
                kind: EffectFailureKind::Panic,
                diagnostic_len: 4095,
                diagnostic_prefix: "pppppppp",
            },
            ExpectedFailure {
                kind: EffectFailureKind::ReturnedError,
                diagnostic_len: 9,
                diagnostic_prefix: "c1 failed",
            },
        ],
    },
];

// ============================================================================
// 3. Boundary & Fail-Closed Lifecycle Ordering Probes
// ============================================================================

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
    let gate = RaceBarrier::new("drain-rendezvous");
    let gate_cb = gate.clone();
    let registration = claimed
        .register_effect(move || async move {
            gate_cb.arrive_and_wait().await;
        })
        .unwrap();
    let closer = tokio::spawn({
        let claimed = claimed.clone();
        async move { claimed.close().await }
    });
    gate.wait_arrived().await;
    assert!(!registration.disarm());
    gate.release();
    assert!(closer.await.unwrap().failures().is_empty());
}

// ============================================================================
// 4. Concurrency & Root Entrypoints (Preserving `t107` Verifier Anchors)
// ============================================================================

cordis_test! {
    async fn effect_group_mode_perturbation_and_aggregation_table() {
        run_effect_group_mode_table(MODE_PERTURBATION_CASES).await;
    }

    async fn sequential_lifo_waits_for_each_child_and_attempts_every_failure() {
        let context = Context::new();
        let group = context
            .experimental_effect_group(EffectGroupStrategy::SequentialLifo)
            .expect("the active root admits one cleanup group");
        let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let gate = RaceBarrier::new("drain-rendezvous");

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
                let gate = gate.clone();
                move || async move {
                    events.send("three:start").unwrap();
                    gate.arrive_and_wait().await;
                    events.send("three:end").unwrap();
                    Ok::<(), io::Error>(())
                }
            })
            .unwrap();

        let closer = tokio::spawn({
            let group = group.clone();
            async move { group.close().await }
        });

        gate.wait_arrived().await;
        assert_eq!(observed.recv().await, Some("three:start"));
        assert!(
            observed.try_recv().is_err(),
            "the next cleanup must not start early"
        );
        gate.release();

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

    async fn exact_child_claim_disarms_only_before_the_core_drain_claims_it() {
        for strategy in [
            EffectGroupStrategy::SequentialLifo,
            EffectGroupStrategy::ReverseStartConcurrentJoin,
        ] {
            verify_manual_child_claim(strategy).await;
        }
    }

    async fn concurrent_and_repeated_close_share_one_terminal_drain() {
        let context = Context::new();
        let group = context
            .experimental_effect_group(EffectGroupStrategy::ReverseStartConcurrentJoin)
            .unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let gate = RaceBarrier::new("drain-rendezvous");
        group
            .effect({
                let runs = Arc::clone(&runs);
                let gate = gate.clone();
                move || async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    gate.arrive_and_wait().await;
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
        gate.wait_arrived().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        gate.release();

        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(first, second);
        assert_eq!(group.close().await, first);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
