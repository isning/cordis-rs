//! Four-section contract, fail-closed rollback, reference-model, and zero-alloc
//! verification suite for `MixinStore` (`ForeignContextCapability::{register_mixin, resolve_mixin}`).

#![cfg(feature = "internal-api")]

#[path = "../../../tests/support/harness.rs"]
mod harness;

use cordis_core::__internal::{
    ForeignContextCapability, ForeignMixinError, StaleForeignGeneration, capture_foreign_context,
};
use cordis_core::service::ServiceName;
use cordis_core::{Context, Plugin, PreparedPlugin};
use harness::{CountingAlloc, SplitMix64, cordis_test};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

struct MixinPublishCase {
    label: &'static str,
    isolate_first_target: bool,
    source_a: &'static str,
    entries_a: &'static [(&'static str, &'static str)],
    source_b: &'static str,
    entries_b: &'static [(&'static str, &'static str)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedMixinError {
    Empty,
    DuplicateTarget,
    TargetOccupied(&'static str),
}

struct MixinRejectCase {
    label: &'static str,
    pre_occupy: &'static [(&'static str, &'static str)],
    attempt_entries: &'static [(&'static str, &'static str)],
    expected: ExpectedMixinError,
    must_remain_vacant: &'static [&'static str],
}

fn to_owned_entries(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(t, k)| ((*t).to_owned(), (*k).to_owned()))
        .collect()
}

fn assert_all_ok(suite: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{suite} failed ({} case(s)):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

struct CaptureCapabilityPlugin {
    slot: Arc<Mutex<Option<ForeignContextCapability>>>,
}

impl Plugin for CaptureCapabilityPlugin {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        let cap = capture_foreign_context(&ctx).expect("live apply generation");
        *self.slot.lock() = Some(cap);
        Ok(())
    }
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

const PUBLISH_CASES: &[MixinPublishCase] = &[
    MixinPublishCase {
        label: "disjoint_targets_in_default_realm",
        isolate_first_target: false,
        source_a: "svc.alpha",
        entries_a: &[("mixin.one", "prop_one"), ("mixin.two", "prop_two")],
        source_b: "svc.beta",
        entries_b: &[("mixin.three", "prop_three")],
    },
    MixinPublishCase {
        label: "same_target_name_isolated_across_service_realms",
        isolate_first_target: true,
        source_a: "svc.tenant_a",
        entries_a: &[("mixin.shared", "key_a"), ("mixin.extra_a", "extra_key_a")],
        source_b: "svc.default_realm",
        entries_b: &[("mixin.shared", "key_b")],
    },
];

#[test]
fn mixin_publish_perturbation_table_isolates_realms_and_withdraws_atomically() {
    let mut failures = Vec::new();

    for case in PUBLISH_CASES {
        let root = Context::new();
        let cap_default = capture_foreign_context(&root).expect("root foreign capability");
        let cap_a = if case.isolate_first_target {
            let first_target = case.entries_a[0].0;
            cap_default
                .enter()
                .expect("enter root generation")
                .with_isolated_service(ServiceName::new(first_target))
        } else {
            cap_default.clone()
        };

        let reg_a = match cap_a
            .register_mixin(case.source_a.to_owned(), to_owned_entries(case.entries_a))
        {
            Ok(reg) => reg,
            Err(err) => {
                failures.push(format!("[{}] register_mixin A failed: {err}", case.label));
                continue;
            }
        };
        let reg_b = match cap_default
            .register_mixin(case.source_b.to_owned(), to_owned_entries(case.entries_b))
        {
            Ok(reg) => reg,
            Err(err) => {
                failures.push(format!("[{}] register_mixin B failed: {err}", case.label));
                continue;
            }
        };

        for (target, expected_key) in case.entries_a {
            match cap_a.resolve_mixin(target) {
                Ok(Some(proj)) => {
                    if proj.source() != case.source_a || proj.key() != *expected_key {
                        failures.push(format!(
                            "[{}] target `{target}` on cap_a resolved ({}, {}), expected ({}, {})",
                            case.label,
                            proj.source(),
                            proj.key(),
                            case.source_a,
                            expected_key
                        ));
                    }
                }
                other => failures.push(format!(
                    "[{}] target `{target}` missing on cap_a: {other:?}",
                    case.label
                )),
            }
        }

        for (target, expected_key) in case.entries_b {
            match cap_default.resolve_mixin(target) {
                Ok(Some(proj)) => {
                    if proj.source() != case.source_b || proj.key() != *expected_key {
                        failures.push(format!(
                            "[{}] target `{target}` on cap_default resolved ({}, {}), expected ({}, {})",
                            case.label,
                            proj.source(),
                            proj.key(),
                            case.source_b,
                            expected_key
                        ));
                    }
                }
                other => failures.push(format!(
                    "[{}] target `{target}` missing on cap_default: {other:?}",
                    case.label
                )),
            }
        }

        // Disposing reg_a must withdraw every target in entries_a (even across mixed realms)
        // while leaving reg_b untouched.
        if !reg_a.dispose() {
            failures.push(format!("[{}] reg_a.dispose() returned false", case.label));
        }
        for (target, _) in case.entries_a {
            if let Ok(Some(proj)) = cap_a.resolve_mixin(target)
                && proj.source() == case.source_a
            {
                failures.push(format!(
                    "[{}] target `{target}` still visible after reg_a.dispose()",
                    case.label
                ));
            }
        }
        for (target, expected_key) in case.entries_b {
            match cap_default.resolve_mixin(target) {
                Ok(Some(proj)) if proj.source() == case.source_b && proj.key() == *expected_key => {
                }
                other => failures.push(format!(
                    "[{}] reg_b target `{target}` disturbed by reg_a.dispose(): {other:?}",
                    case.label
                )),
            }
        }

        if !reg_b.dispose() {
            failures.push(format!("[{}] reg_b.dispose() returned false", case.label));
        }
    }

    assert_all_ok("PUBLISH_CASES", failures);
}

// ============================================================================
// 3. Boundary & Fail-Closed Table
// ============================================================================

const REJECT_CASES: &[MixinRejectCase] = &[
    MixinRejectCase {
        label: "empty_projection_set_rejected",
        pre_occupy: &[],
        attempt_entries: &[],
        expected: ExpectedMixinError::Empty,
        must_remain_vacant: &["unused"],
    },
    MixinRejectCase {
        label: "duplicate_target_in_same_batch_rolls_back_completely",
        pre_occupy: &[],
        attempt_entries: &[
            ("batch.first", "k1"),
            ("batch.dup", "k2"),
            ("batch.dup", "k3"),
        ],
        expected: ExpectedMixinError::DuplicateTarget,
        must_remain_vacant: &["batch.first", "batch.dup"],
    },
    MixinRejectCase {
        label: "partial_collision_with_occupied_target_leaves_zero_residue",
        pre_occupy: &[("occupied.mid", "orig_key")],
        attempt_entries: &[
            ("vacant.before", "k_before"),
            ("occupied.mid", "k_conflict"),
            ("vacant.after", "k_after"),
        ],
        expected: ExpectedMixinError::TargetOccupied("occupied.mid"),
        must_remain_vacant: &["vacant.before", "vacant.after"],
    },
];

#[test]
fn mixin_fail_closed_table_rejects_invalid_batches_with_zero_partial_residue() {
    let mut failures = Vec::new();

    for case in REJECT_CASES {
        let root = Context::new();
        let cap = capture_foreign_context(&root).expect("root capability");
        let _pre = if !case.pre_occupy.is_empty() {
            Some(
                cap.register_mixin("svc.pre".to_owned(), to_owned_entries(case.pre_occupy))
                    .expect("pre_occupy registration succeeds"),
            )
        } else {
            None
        };

        let result = cap.register_mixin(
            "svc.attempt".to_owned(),
            to_owned_entries(case.attempt_entries),
        );
        let matched = match (&result, case.expected) {
            (Err(ForeignMixinError::Empty), ExpectedMixinError::Empty) => true,
            (Err(ForeignMixinError::DuplicateTarget), ExpectedMixinError::DuplicateTarget) => true,
            (
                Err(ForeignMixinError::TargetOccupied { target }),
                ExpectedMixinError::TargetOccupied(exp),
            ) => target == exp,
            _ => false,
        };
        if !matched {
            failures.push(format!(
                "[{}] unexpected outcome: got {:?}, expected {:?}",
                case.label,
                result.err(),
                case.expected
            ));
        }

        for vacant in case.must_remain_vacant {
            if cap.resolve_mixin(vacant).expect("live resolve").is_some() {
                failures.push(format!(
                    "[{}] failed batch left partial residue on `{vacant}`",
                    case.label
                ));
            }
        }
        for (occ_target, occ_key) in case.pre_occupy {
            let resolved = cap.resolve_mixin(occ_target).expect("live resolve");
            if !resolved
                .as_ref()
                .is_some_and(|p| p.source() == "svc.pre" && p.key() == *occ_key)
            {
                failures.push(format!(
                    "[{}] pre-occupied target `{occ_target}` mutated to {resolved:?}",
                    case.label
                ));
            }
        }
    }

    assert_all_ok("REJECT_CASES", failures);
}

cordis_test! {
    async fn stale_generation_and_late_dispose_never_evict_replacement_occurrence() {
        let root = Context::new();
        let root_cap = capture_foreign_context(&root).expect("root capability");

        let slot = Arc::new(Mutex::new(None));
        let handle = root
            .spawn(PreparedPlugin::from_input(
                CaptureCapabilityPlugin {
                    slot: Arc::clone(&slot),
                },
                (),
            ))
            .await
            .expect("spawn mixin owner");

        let child_cap = slot.lock().clone().expect("captured child capability");
        let stale_reg = child_cap
            .register_mixin(
                "svc.old_gen".to_owned(),
                vec![("shared.target".to_owned(), "old_key".to_owned())],
            )
            .expect("register on live child generation");
        assert_eq!(
            root_cap
                .resolve_mixin("shared.target")
                .unwrap()
                .unwrap()
                .key(),
            "old_key"
        );

        // Disposing the owning Fiber withdraws the mixin during generation cleanup.
        handle.dispose().await.expect("dispose child fiber");
        assert_eq!(root_cap.resolve_mixin("shared.target").unwrap(), None);

        // Closed generation rejects both register_mixin and resolve_mixin.
        assert!(matches!(
            child_cap.register_mixin(
                "svc.closed".to_owned(),
                vec![("shared.target".to_owned(), "closed_key".to_owned())],
            ),
            Err(ForeignMixinError::StaleGeneration)
        ));
        assert_eq!(
            child_cap.resolve_mixin("shared.target"),
            Err(StaleForeignGeneration)
        );

        // A fresh replacement registered on the same target must survive late stale_reg.dispose().
        let replacement = root_cap
            .register_mixin(
                "svc.replacement".to_owned(),
                vec![("shared.target".to_owned(), "new_key".to_owned())],
            )
            .expect("register replacement on vacated target");
        assert!(
            !stale_reg.dispose(),
            "stale registration handle must report false after generation teardown"
        );
        let current = root_cap
            .resolve_mixin("shared.target")
            .unwrap()
            .expect("replacement must remain visible");
        assert_eq!(current.source(), "svc.replacement");
        assert_eq!(current.key(), "new_key");
        assert!(replacement.dispose());
        assert_eq!(root_cap.resolve_mixin("shared.target").unwrap(), None);
    }
}

// ============================================================================
// 4. Concurrency / SplitMix64 Reference-Model / CountingAlloc Probes
// ============================================================================

#[test]
fn splitmix64_reference_model_matches_two_level_mixin_store_across_realms() {
    const TARGET_POOL: &[&str] = &[
        "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
    ];
    let root = Context::new();
    let base_cap = capture_foreign_context(&root).expect("root capability");
    let entered = base_cap.enter().expect("enter root");

    // Realm 0: default; Realm 1 & 2: isolated across all pool targets.
    let mut maps_1 = Vec::new();
    let mut maps_2 = Vec::new();
    for &t in TARGET_POOL {
        maps_1.push((ServiceName::new(t), entered.new_service_realm()));
        maps_2.push((ServiceName::new(t), entered.new_service_realm()));
    }
    let realms = [
        base_cap.clone(),
        entered.with_service_realms(maps_1).unwrap(),
        entered.with_service_realms(maps_2).unwrap(),
    ];

    let mut rng = SplitMix64::new(0x51A7_C0DE_2026_0003);
    let mut model: HashMap<(usize, &'static str), (u64, String, String)> = HashMap::new();
    let mut active_regs: Vec<(u64, usize, Vec<&'static str>, _)> = Vec::new();
    let mut next_seq = 1u64;

    for step in 0..220 {
        let op = rng.next_range(3);
        match op {
            0 => {
                // Attempt atomic multi-target registration in a random realm.
                let r_idx = rng.next_range(realms.len());
                let count = 1 + rng.next_range(3);
                let mut batch_targets = Vec::with_capacity(count);
                let mut batch_entries = Vec::with_capacity(count);
                for i in 0..count {
                    let t = *rng.choose(TARGET_POOL);
                    batch_targets.push(t);
                    batch_entries.push((t.to_owned(), format!("k_{step}_{i}")));
                }
                let src = format!("src_{step}");
                let has_dup = {
                    let mut seen = std::collections::HashSet::new();
                    batch_targets.iter().any(|t| !seen.insert(*t))
                };
                let first_occupied = batch_targets
                    .iter()
                    .copied()
                    .find(|t| model.contains_key(&(r_idx, *t)));

                let res = realms[r_idx].register_mixin(src.clone(), batch_entries.clone());
                if has_dup {
                    assert!(matches!(res, Err(ForeignMixinError::DuplicateTarget)));
                } else if let Some(occ) = first_occupied {
                    assert!(matches!(
                        res,
                        Err(ForeignMixinError::TargetOccupied { ref target }) if target == occ
                    ));
                } else {
                    let reg = res.expect("disjoint batch must succeed");
                    let seq = next_seq;
                    next_seq += 1;
                    for (&t, (_, k)) in batch_targets.iter().zip(batch_entries.iter()) {
                        model.insert((r_idx, t), (seq, src.clone(), k.clone()));
                    }
                    active_regs.push((seq, r_idx, batch_targets, reg));
                }
            }
            1 if !active_regs.is_empty() => {
                // Withdraw one active registration and verify O(k) exact removal.
                let pick = rng.next_range(active_regs.len());
                let (seq, r_idx, targets, reg) = active_regs.swap_remove(pick);
                assert!(reg.dispose(), "live registration dispose at step {step}");
                for t in targets {
                    let removed = model.remove(&(r_idx, t));
                    assert_eq!(removed.map(|v| v.0), Some(seq));
                }
            }
            _ => {}
        }

        // Cross-check every (realm, target) cell against the reference model.
        for (r_idx, cap) in realms.iter().enumerate() {
            for &t in TARGET_POOL {
                let actual = cap.resolve_mixin(t).expect("live resolve");
                let expected = model.get(&(r_idx, t));
                match (actual, expected) {
                    (None, None) => {}
                    (Some(proj), Some((_, exp_src, exp_key))) => {
                        assert_eq!(
                            proj.source(),
                            exp_src,
                            "step {step} realm {r_idx} target {t}"
                        );
                        assert_eq!(proj.key(), exp_key, "step {step} realm {r_idx} target {t}");
                    }
                    (a, e) => panic!(
                        "step {step} realm {r_idx} target `{t}` mismatch: actual={a:?}, expected={e:?}"
                    ),
                }
            }
        }
    }
}

#[test]
fn warm_resolve_mixin_performs_zero_heap_allocations_on_hit_and_miss() {
    let root = Context::new();
    let cap = capture_foreign_context(&root).expect("root capability");
    let reg = cap
        .register_mixin(
            "svc.zero_alloc".to_owned(),
            vec![("warm.target".to_owned(), "warm_prop".to_owned())],
        )
        .expect("register warm target");

    // Warm up once before measuring.
    assert!(cap.resolve_mixin("warm.target").unwrap().is_some());
    assert!(cap.resolve_mixin("missing.target").unwrap().is_none());

    let hit = CountingAlloc::assert_zero_allocs("MixinStore::resolve hit", || {
        cap.resolve_mixin("warm.target")
            .expect("valid generation")
            .expect("target registered")
    });
    assert_eq!(hit.source(), "svc.zero_alloc");
    assert_eq!(hit.key(), "warm_prop");

    let miss = CountingAlloc::assert_zero_allocs("MixinStore::resolve miss", || {
        cap.resolve_mixin("missing.target")
            .expect("valid generation")
    });
    assert_eq!(miss, None);

    assert!(reg.dispose());
}
