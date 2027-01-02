//! Covering-inspection two-mutator Loom model extracted from `loom_inertia.rs`.

use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;

#[test]
fn two_mutations_preserve_revision_inspection_coverage() {
    two_mutator_model(|inspected, observed_revision| inspected >= observed_revision);
}

#[test]
#[should_panic(expected = "intermediate acknowledgement outran its target inspection")]
fn unguarded_intermediate_acknowledgement_is_detected() {
    two_mutator_model(|_inspected, _observed_revision| true);
}

fn two_mutator_model(acknowledgement_permitted: fn(usize, usize) -> bool) {
    let mut builder = loom::model::Builder::new();
    builder.max_threads = 4; // main + two mutators + holder
    builder.max_branches = 48;
    let preemption_bound = std::env::var("CORDIS_LOOM_INERTIA_PREEMPTION_BOUND")
        .ok()
        .map(|value| {
            value
                .parse()
                .expect("CORDIS_LOOM_INERTIA_PREEMPTION_BOUND must be an integer")
        })
        .unwrap_or(3);
    builder.preemption_bound = Some(preemption_bound);
    builder.max_permutations = None;
    builder.max_duration = None;
    eprintln!(
        "CORDIS_LOOM_RANGE actors=4 max_threads=4 max_branches=48 preemption_bound={preemption_bound} max_permutations=none max_duration=none"
    );
    builder.check(move || {
        let committed = Arc::new(AtomicUsize::new(0));
        let settled = Arc::new(AtomicUsize::new(0));
        let target_version = Arc::new(Mutex::new(0usize));

        let spawn_mutator = |committed: Arc<AtomicUsize>, target_version: Arc<Mutex<usize>>| {
            thread::spawn(move || {
                let mut target = target_version.lock().unwrap();
                let revision = committed.fetch_add(1, Ordering::SeqCst) + 1;
                *target = revision;
            })
        };

        let a = spawn_mutator(committed.clone(), target_version.clone());
        let b = spawn_mutator(committed.clone(), target_version.clone());

        let holder = {
            let committed = committed.clone();
            let settled = settled.clone();
            let target_version = target_version.clone();
            thread::spawn(move || {
                let mut acknowledgements = Vec::new();
                let inspected = *target_version.lock().unwrap();
                thread::yield_now();
                let observed_revision = committed.load(Ordering::SeqCst);

                if acknowledgement_permitted(inspected, observed_revision) {
                    settled.store(observed_revision, Ordering::SeqCst);
                    acknowledgements.push((inspected, observed_revision));
                }
                acknowledgements
            })
        };

        a.join().unwrap();
        b.join().unwrap();
        let acknowledgements = holder.join().unwrap();

        for &(inspected, acknowledged_revision) in &acknowledgements {
            assert!(
                acknowledged_revision <= inspected,
                "intermediate acknowledgement outran its target inspection: revision {acknowledged_revision}, target version {inspected}"
            );
        }
        assert_eq!(
            settled.load(Ordering::SeqCst),
            acknowledgements
                .last()
                .map_or(0, |&(_, acknowledged_revision)| acknowledged_revision),
            "oracle events diverged from the holder's published acknowledgement"
        );

        let inspected = *target_version.lock().unwrap();
        let observed_revision = committed.load(Ordering::SeqCst);
        assert!(
            inspected >= observed_revision,
            "final drain inspected target {inspected} behind revision {observed_revision}"
        );
        settled.store(observed_revision, Ordering::SeqCst);

        assert_eq!(observed_revision, 2);
        assert_eq!(inspected, 2);
        assert_eq!(settled.load(Ordering::SeqCst), 2);
    });
    eprintln!("CORDIS_LOOM_RESULT declared_range_completed preemption_bound={preemption_bound}");
}
