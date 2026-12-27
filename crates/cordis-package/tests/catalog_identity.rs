//! Four-section contract suite for pure Level-0 prepared target identity,
//! phase/failure vocabulary, empty-field fail-closed validation, and
//! collision-free `CatalogFingerprint` single-field perturbation.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::error::Error as _;

use cordis_package::{
    CatalogBuildError, CatalogFingerprint, CatalogResolveError, PreparedTargetIdentity,
    PreparedTargetSpec, Sha256Digest, TargetFailure, TargetPhase, TargetTerminalState,
};
use harness::{CountingAlloc, SplitMix64};
use sha2::{Digest as _, Sha256};

// ============================================================================
// 1. Runner & Rig
// ============================================================================

fn digest_byte(tag: u8) -> Sha256Digest {
    Sha256Digest::from_bytes([tag; 32])
}

fn baseline_spec() -> PreparedTargetSpec<'static> {
    PreparedTargetSpec {
        resolve_key: "ui-session",
        package_name: "@cordis/ui-session",
        package_version: Some("1.2.3"),
        artifact_sha256: digest_byte(0x11),
        entrypoint: "./dist/index.mjs",
        module_graph_sha256: Some(digest_byte(0x22)),
        executor_id: "v8-actor",
        executor_abi: "cordis-js-v8@1",
        semantic_profile: "cordis@4.0.0-rc.13-exact",
        environment_profile: "node-esm",
    }
}

fn reference_catalog_digest<'a>(
    entries: impl IntoIterator<Item = (&'a PreparedTargetIdentity, Option<&'a TargetFailure>)>,
) -> Sha256Digest {
    fn push_field(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }

    let mut hasher = Sha256::new();
    push_field(&mut hasher, b"cordis-prepared-target-catalog-v2");
    for (id, failure) in entries {
        push_field(&mut hasher, id.resolve_key().as_bytes());
        push_field(&mut hasher, id.package_name().as_bytes());
        match id.package_version() {
            None => hasher.update([0u8]),
            Some(ver) => {
                hasher.update([1u8]);
                push_field(&mut hasher, ver.as_bytes());
            }
        }
        hasher.update(id.artifact_sha256().as_bytes());
        push_field(&mut hasher, id.entrypoint().as_bytes());
        match id.module_graph_sha256() {
            None => hasher.update([0u8]),
            Some(graph) => {
                hasher.update([1u8]);
                hasher.update(graph.as_bytes());
            }
        }
        push_field(&mut hasher, id.executor_id().as_bytes());
        push_field(&mut hasher, id.executor_abi().as_bytes());
        push_field(&mut hasher, id.semantic_profile().as_bytes());
        push_field(&mut hasher, id.environment_profile().as_bytes());
        match failure {
            None => hasher.update([0u8]),
            Some(fail) => {
                hasher.update([1u8]);
                push_field(&mut hasher, fail.phase().as_str().as_bytes());
                push_field(&mut hasher, fail.diagnostic().as_bytes());
            }
        }
    }
    Sha256Digest::from_bytes(hasher.finalize().into())
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Table
// ============================================================================

struct PhaseVocabularyCase {
    name: &'static str,
    phase: TargetPhase,
    expected_str: &'static str,
}

const PHASE_VOCABULARY_CASES: &[PhaseVocabularyCase] = &[
    PhaseVocabularyCase {
        name: "acquisition",
        phase: TargetPhase::Acquisition,
        expected_str: "acquisition",
    },
    PhaseVocabularyCase {
        name: "integrity",
        phase: TargetPhase::Integrity,
        expected_str: "integrity",
    },
    PhaseVocabularyCase {
        name: "trust",
        phase: TargetPhase::Trust,
        expected_str: "trust",
    },
    PhaseVocabularyCase {
        name: "package_graph",
        phase: TargetPhase::PackageGraph,
        expected_str: "package-graph",
    },
    PhaseVocabularyCase {
        name: "executor_abi",
        phase: TargetPhase::ExecutorAbi,
        expected_str: "executor-abi",
    },
    PhaseVocabularyCase {
        name: "compile",
        phase: TargetPhase::Compile,
        expected_str: "compile",
    },
    PhaseVocabularyCase {
        name: "occurrence_config",
        phase: TargetPhase::OccurrenceConfig,
        expected_str: "occurrence-config",
    },
    PhaseVocabularyCase {
        name: "occurrence_inject",
        phase: TargetPhase::OccurrenceInject,
        expected_str: "occurrence-inject",
    },
    PhaseVocabularyCase {
        name: "occurrence_prepare",
        phase: TargetPhase::OccurrencePrepare,
        expected_str: "occurrence-prepare",
    },
];

#[test]
fn target_phase_vocabulary_and_resolve_error_formatting_table() {
    let mut failures = Vec::new();
    for case in PHASE_VOCABULARY_CASES {
        if case.phase.as_str() != case.expected_str {
            failures.push(format!(
                "[{}] phase.as_str() expected {:?}, got {:?}",
                case.name,
                case.expected_str,
                case.phase.as_str()
            ));
            continue;
        }
        let target_failure =
            TargetFailure::new(case.phase, format!("{} failed closed", case.name)).unwrap();
        if target_failure.phase() != case.phase
            || target_failure.terminal_state() != TargetTerminalState::Failed
            || target_failure.terminal_state().as_str() != "failed"
        {
            failures.push(format!(
                "[{}] TargetFailure accessors mismatched",
                case.name
            ));
        }
        let resolve_err = CatalogResolveError::new("plugin-key", target_failure.clone());
        let expected_display = format!(
            "target `plugin-key` phase={} terminal=failed: {}",
            case.expected_str,
            target_failure.diagnostic()
        );
        if resolve_err.resolve_key() != "plugin-key"
            || resolve_err.phase() != case.phase
            || resolve_err.terminal_state() != TargetTerminalState::Failed
            || resolve_err.diagnostic() != target_failure.diagnostic()
            || resolve_err.to_string() != expected_display
            || resolve_err.source().is_some()
        {
            failures.push(format!(
                "[{}] CatalogResolveError contract mismatch: got {:?}",
                case.name,
                resolve_err.to_string()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "PhaseVocabularyCase failures:\n{}",
        failures.join("\n")
    );
}

struct PerturbationCase {
    name: &'static str,
    mutate_spec: fn(&mut PreparedTargetSpec<'static>),
    failure: Option<(TargetPhase, &'static str)>,
}

const PERTURBATION_CASES: &[PerturbationCase] = &[
    PerturbationCase {
        name: "resolve_key",
        mutate_spec: |s| s.resolve_key = "ui-session-v2",
        failure: None,
    },
    PerturbationCase {
        name: "package_name",
        mutate_spec: |s| s.package_name = "@cordis/ui-session-alt",
        failure: None,
    },
    PerturbationCase {
        name: "package_version_value",
        mutate_spec: |s| s.package_version = Some("1.2.4"),
        failure: None,
    },
    PerturbationCase {
        name: "package_version_none",
        mutate_spec: |s| s.package_version = None,
        failure: None,
    },
    PerturbationCase {
        name: "artifact_sha256",
        mutate_spec: |s| s.artifact_sha256 = digest_byte(0x12),
        failure: None,
    },
    PerturbationCase {
        name: "entrypoint",
        mutate_spec: |s| s.entrypoint = "./dist/worker.mjs",
        failure: None,
    },
    PerturbationCase {
        name: "module_graph_sha256_value",
        mutate_spec: |s| s.module_graph_sha256 = Some(digest_byte(0x23)),
        failure: None,
    },
    PerturbationCase {
        name: "module_graph_sha256_none",
        mutate_spec: |s| s.module_graph_sha256 = None,
        failure: None,
    },
    PerturbationCase {
        name: "executor_id",
        mutate_spec: |s| s.executor_id = "embedded-bun",
        failure: None,
    },
    PerturbationCase {
        name: "executor_abi",
        mutate_spec: |s| s.executor_abi = "cordis-js-bun@1",
        failure: None,
    },
    PerturbationCase {
        name: "semantic_profile",
        mutate_spec: |s| s.semantic_profile = "cordis@4.0.0-selected",
        failure: None,
    },
    PerturbationCase {
        name: "environment_profile",
        mutate_spec: |s| s.environment_profile = "minimal-ecmascript",
        failure: None,
    },
    PerturbationCase {
        name: "binding_outcome_ready_to_compile_failure",
        mutate_spec: |_| {},
        failure: Some((TargetPhase::Compile, "syntax failure")),
    },
    PerturbationCase {
        name: "binding_outcome_phase_perturbation",
        mutate_spec: |_| {},
        failure: Some((TargetPhase::Trust, "syntax failure")),
    },
    PerturbationCase {
        name: "binding_outcome_diagnostic_perturbation",
        mutate_spec: |_| {},
        failure: Some((TargetPhase::Compile, "abi mismatch")),
    },
];

#[test]
fn identity_accessors_and_eleven_coordinate_fingerprint_perturbation_table() {
    let base_spec = baseline_spec();
    let base_id = PreparedTargetIdentity::new(base_spec).expect("baseline identity valid");
    assert_eq!(base_id.resolve_key(), base_spec.resolve_key);
    assert_eq!(base_id.package_name(), base_spec.package_name);
    assert_eq!(base_id.package_version(), base_spec.package_version);
    assert_eq!(base_id.artifact_sha256(), base_spec.artifact_sha256);
    assert_eq!(base_id.entrypoint(), base_spec.entrypoint);
    assert_eq!(base_id.module_graph_sha256(), base_spec.module_graph_sha256);
    assert_eq!(base_id.executor_id(), base_spec.executor_id);
    assert_eq!(base_id.executor_abi(), base_spec.executor_abi);
    assert_eq!(base_id.semantic_profile(), base_spec.semantic_profile);
    assert_eq!(base_id.environment_profile(), base_spec.environment_profile);

    let base_fp = CatalogFingerprint::compute([(&base_id, None)]);
    let expected_digest = reference_catalog_digest([(&base_id, None)]);
    assert_eq!(base_fp.as_digest(), expected_digest);
    assert_eq!(base_fp, CatalogFingerprint::from_digest(expected_digest));
    assert_eq!(base_fp.to_hex(), expected_digest.to_hex());
    assert_eq!(base_fp.to_hex_bytes(), expected_digest.to_hex_bytes());

    let mut failures = Vec::new();
    let mut seen_fingerprints = vec![("baseline", base_fp)];

    for case in PERTURBATION_CASES {
        let mut spec = baseline_spec();
        (case.mutate_spec)(&mut spec);
        let id = PreparedTargetIdentity::new(spec).expect("perturbed spec valid");
        let fail_val = case
            .failure
            .map(|(phase, diag)| TargetFailure::new(phase, diag).unwrap());
        let fp = CatalogFingerprint::compute([(&id, fail_val.as_ref())]);
        let ref_digest = reference_catalog_digest([(&id, fail_val.as_ref())]);
        if fp.as_digest() != ref_digest {
            failures.push(format!(
                "[{}] fingerprint diverged from reference encoding",
                case.name
            ));
        }
        for (prev_name, prev_fp) in &seen_fingerprints {
            if *prev_fp == fp {
                failures.push(format!(
                    "[{}] collided with [{}] ({})",
                    case.name,
                    prev_name,
                    fp.to_hex()
                ));
            }
        }
        seen_fingerprints.push((case.name, fp));
    }

    // Verify multi-entry ordering sensitivity and empty-catalog determinism.
    let mut second_spec = baseline_spec();
    second_spec.resolve_key = "ui-router";
    let second_id = PreparedTargetIdentity::new(second_spec).unwrap();
    let fp_ab = CatalogFingerprint::compute([(&base_id, None), (&second_id, None)]);
    let fp_ba = CatalogFingerprint::compute([(&second_id, None), (&base_id, None)]);
    let fp_empty = CatalogFingerprint::compute(std::iter::empty());
    if fp_ab == fp_ba || fp_ab == base_fp || fp_empty == base_fp {
        failures.push("entry ordering or cardinality failed to perturb fingerprint".to_owned());
    }

    assert!(
        failures.is_empty(),
        "PerturbationCase failures:\n{}",
        failures.join("\n")
    );
}

// ============================================================================
// 3. Boundary & Fail-Closed Table
// ============================================================================

struct EmptyFieldCase {
    name: &'static str,
    mutate_spec: fn(&mut PreparedTargetSpec<'static>),
    expected_field: &'static str,
}

const EMPTY_FIELD_CASES: &[EmptyFieldCase] = &[
    EmptyFieldCase {
        name: "empty_resolve_key",
        mutate_spec: |s| s.resolve_key = "",
        expected_field: "resolve key",
    },
    EmptyFieldCase {
        name: "empty_package_name",
        mutate_spec: |s| s.package_name = "",
        expected_field: "package name",
    },
    EmptyFieldCase {
        name: "empty_some_package_version",
        mutate_spec: |s| s.package_version = Some(""),
        expected_field: "package version",
    },
    EmptyFieldCase {
        name: "empty_entrypoint",
        mutate_spec: |s| s.entrypoint = "",
        expected_field: "entrypoint",
    },
    EmptyFieldCase {
        name: "empty_executor_id",
        mutate_spec: |s| s.executor_id = "",
        expected_field: "executor id",
    },
    EmptyFieldCase {
        name: "empty_executor_abi",
        mutate_spec: |s| s.executor_abi = "",
        expected_field: "executor ABI",
    },
    EmptyFieldCase {
        name: "empty_semantic_profile",
        mutate_spec: |s| s.semantic_profile = "",
        expected_field: "semantic profile",
    },
    EmptyFieldCase {
        name: "empty_environment_profile",
        mutate_spec: |s| s.environment_profile = "",
        expected_field: "environment profile",
    },
];

#[test]
fn empty_identity_coordinates_and_diagnostics_fail_closed_table() {
    let mut failures = Vec::new();
    for case in EMPTY_FIELD_CASES {
        let mut spec = baseline_spec();
        (case.mutate_spec)(&mut spec);
        match PreparedTargetIdentity::new(spec) {
            Err(CatalogBuildError::EmptyField(field)) if field == case.expected_field => {}
            other => failures.push(format!(
                "[{}] expected EmptyField({:?}), got {:?}",
                case.name, case.expected_field, other
            )),
        }
    }

    match TargetFailure::new(TargetPhase::Integrity, "") {
        Err(CatalogBuildError::EmptyField("failure diagnostic")) => {}
        other => failures.push(format!(
            "[empty_failure_diagnostic] expected EmptyField(\"failure diagnostic\"), got {other:?}"
        )),
    }

    let dup_err = CatalogBuildError::DuplicateResolveKey("dup-key".to_owned());
    if dup_err.to_string() != "catalog resolve key `dup-key` is declared more than once" {
        failures.push(format!("unexpected DuplicateResolveKey display: {dup_err}"));
    }

    assert!(
        failures.is_empty(),
        "EmptyFieldCase failures:\n{}",
        failures.join("\n")
    );
}

// ============================================================================
// 4. CountingAlloc Zero-Alloc Receipt & SplitMix64 Collision Probes
// ============================================================================

#[test]
fn catalog_fingerprint_compute_and_hex_bytes_perform_zero_heap_allocations() {
    let id = PreparedTargetIdentity::new(baseline_spec()).unwrap();
    let fail = TargetFailure::new(TargetPhase::PackageGraph, "cyclic root").unwrap();

    let fp = CountingAlloc::assert_zero_allocs("CatalogFingerprint::compute", || {
        CatalogFingerprint::compute([(&id, None), (&id, Some(&fail))])
    });
    let hex_bytes =
        CountingAlloc::assert_zero_allocs("CatalogFingerprint::to_hex_bytes", || fp.to_hex_bytes());
    assert_eq!(std::str::from_utf8(&hex_bytes).unwrap(), fp.to_hex());

    let mut rng = SplitMix64::new(0xC0DE_CA7A_1060_0013);
    let mut prev = fp;
    for round in 0..64 {
        let mut raw_art = [0u8; 32];
        let mut raw_graph = [0u8; 32];
        rng.fill_bytes(&mut raw_art);
        rng.fill_bytes(&mut raw_graph);
        let key = format!("k-{round}-{}", rng.next_u32());
        let candidate = PreparedTargetIdentity::new(PreparedTargetSpec {
            resolve_key: &key,
            package_name: "@cordis/fuzz",
            package_version: rng.next_bool().then_some("0.1.0"),
            artifact_sha256: Sha256Digest::from_bytes(raw_art),
            entrypoint: "./index.mjs",
            module_graph_sha256: rng
                .next_bool()
                .then_some(Sha256Digest::from_bytes(raw_graph)),
            executor_id: "v8",
            executor_abi: "v8@1",
            semantic_profile: "exact",
            environment_profile: "node",
        })
        .unwrap();
        let next_fp = CatalogFingerprint::compute([(&candidate, None)]);
        assert_ne!(next_fp, prev, "SplitMix64 round {round} collided");
        prev = next_fp;
    }
}
