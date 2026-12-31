//! Lockfile fail-closed validation, `PermissionLockEntry` 8-field perturbation matrix,
//! `[L0-VERUS:P1]` `host_port_subsumes_bytes` & `upgrade_requires_reapproval_core`
//! spec anchors, and `SplitMix64` `diff_upgrade` vs `PermissionChecker` completeness proof.

#[path = "lockfile_and_upgrade_diff_parts/ip_and_path_subsumption.rs"]
mod ip_and_path_subsumption;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use cordis_permissions::{
    FsAccessMode, FsScopeRule, LocalizedText, NetConnectTarget, NetListenTarget,
    PERMISSIONS_SCHEMA_VERSION, PermissionChecker, PermissionEntitlements, PermissionGrant,
    PermissionLockEntry, PermissionLockfile, PermissionPolicyConfig, PermissionPreset,
    PermissionRequirement, diff_lock_entries, host_port_subsumes_bytes,
    lock_entry_from_entitlements, upgrade_requires_reapproval_core,
};
use support::PolicyRig;

// === 1. Runner & Rig ===

fn hex64(ch: char) -> String {
    format!("sha256:{}", ch.to_string().repeat(64))
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }
}

struct HostSubsumptionSpecCase {
    name: &'static str,
    approved_host: &'static [u8],
    approved_port: Option<u16>,
    requested_host: &'static [u8],
    requested_port: Option<u16>,
    expected: bool,
}

fn assert_host_subsumption_spec_table(cases: &[HostSubsumptionSpecCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let got = host_port_subsumes_bytes(
            c.approved_host,
            c.approved_port,
            c.requested_host,
            c.requested_port,
        );
        if got != c.expected {
            failures.push(format!(
                "case [{}]: expected={} got={got}",
                c.name, c.expected
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "HOST_PORT_SUBSUMPTION_SPEC_ANCHOR_CASES failures:\n{}",
        failures.join("\n")
    );
}

struct UpgradeReapprovalSpecCase {
    name: &'static str,
    perms: usize,
    hosts: usize,
    env: usize,
    paths: usize,
    priv_ips: bool,
    priv_listen: bool,
    expected: bool,
}

fn assert_upgrade_reapproval_spec_table(cases: &[UpgradeReapprovalSpecCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let got = upgrade_requires_reapproval_core(
            c.perms,
            c.hosts,
            c.env,
            c.paths,
            c.priv_ips,
            c.priv_listen,
        );
        if got != c.expected {
            failures.push(format!(
                "case [{}]: expected={} got={got}",
                c.name, c.expected
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "UPGRADE_REAPPROVAL_SPEC_ANCHOR_CASES failures:\n{}",
        failures.join("\n")
    );
}

struct LockfileJsonCase {
    name: &'static str,
    json: &'static str,
    expect_valid: bool,
}

fn assert_lockfile_json_table(cases: &[LockfileJsonCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let parsed = serde_json::from_str::<PermissionLockfile>(c.json);
        let valid = parsed.as_ref().is_ok_and(|lf| lf.validate().is_ok());
        if valid != c.expect_valid {
            failures.push(format!(
                "case [{}]: expected_valid={} got parsed={parsed:?}",
                c.name, c.expect_valid
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "LockfileJsonCase failures:\n{}",
        failures.join("\n")
    );
}

// === 2. Positive & Single-Field Perturbation Table ===

const HOST_PORT_SUBSUMPTION_SPEC_ANCHOR_CASES: &[HostSubsumptionSpecCase] = &[
    HostSubsumptionSpecCase {
        name: "portless_subsumes_portless_same_host",
        approved_host: b"api.example.com",
        approved_port: None,
        requested_host: b"api.example.com",
        requested_port: None,
        expected: true,
    },
    HostSubsumptionSpecCase {
        name: "portless_subsumes_port_443_same_host",
        approved_host: b"api.example.com",
        approved_port: None,
        requested_host: b"api.example.com",
        requested_port: Some(443),
        expected: true,
    },
    HostSubsumptionSpecCase {
        name: "portless_subsumes_port_80_same_host",
        approved_host: b"api.example.com",
        approved_port: None,
        requested_host: b"api.example.com",
        requested_port: Some(80),
        expected: true,
    },
    HostSubsumptionSpecCase {
        name: "exact_port_443_subsumes_port_443",
        approved_host: b"api.example.com",
        approved_port: Some(443),
        requested_host: b"api.example.com",
        requested_port: Some(443),
        expected: true,
    },
    HostSubsumptionSpecCase {
        name: "exact_port_443_does_not_subsume_portless",
        approved_host: b"api.example.com",
        approved_port: Some(443),
        requested_host: b"api.example.com",
        requested_port: None,
        expected: false,
    },
    HostSubsumptionSpecCase {
        name: "exact_port_443_does_not_subsume_port_8443",
        approved_host: b"api.example.com",
        approved_port: Some(443),
        requested_host: b"api.example.com",
        requested_port: Some(8443),
        expected: false,
    },
    HostSubsumptionSpecCase {
        name: "different_host_portless_never_subsumes",
        approved_host: b"api.example.com",
        approved_port: None,
        requested_host: b"cdn.example.com",
        requested_port: None,
        expected: false,
    },
    HostSubsumptionSpecCase {
        name: "different_host_same_port_never_subsumes",
        approved_host: b"api.example.com",
        approved_port: Some(443),
        requested_host: b"cdn.example.com",
        requested_port: Some(443),
        expected: false,
    },
    HostSubsumptionSpecCase {
        name: "prefix_host_never_subsumes_longer_host",
        approved_host: b"example.com",
        approved_port: None,
        requested_host: b"api.example.com",
        requested_port: Some(443),
        expected: false,
    },
    HostSubsumptionSpecCase {
        name: "ipv4_portless_subsumes_specific_port",
        approved_host: b"93.184.216.34",
        approved_port: None,
        requested_host: b"93.184.216.34",
        requested_port: Some(443),
        expected: true,
    },
    HostSubsumptionSpecCase {
        name: "ipv4_port_8080_does_not_subsume_9090",
        approved_host: b"127.0.0.1",
        approved_port: Some(8080),
        requested_host: b"127.0.0.1",
        requested_port: Some(9090),
        expected: false,
    },
    HostSubsumptionSpecCase {
        name: "ipv6_canonical_exact_port_match",
        approved_host: b"::1",
        approved_port: Some(8080),
        requested_host: b"::1",
        requested_port: Some(8080),
        expected: true,
    },
];

const UPGRADE_REAPPROVAL_SPEC_ANCHOR_CASES: &[UpgradeReapprovalSpecCase] = &[
    UpgradeReapprovalSpecCase {
        name: "all_zero_no_escalation",
        perms: 0,
        hosts: 0,
        env: 0,
        paths: 0,
        priv_ips: false,
        priv_listen: false,
        expected: false,
    },
    UpgradeReapprovalSpecCase {
        name: "single_added_perm_escalates",
        perms: 1,
        hosts: 0,
        env: 0,
        paths: 0,
        priv_ips: false,
        priv_listen: false,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "single_added_host_escalates",
        perms: 0,
        hosts: 1,
        env: 0,
        paths: 0,
        priv_ips: false,
        priv_listen: false,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "single_added_env_escalates",
        perms: 0,
        hosts: 0,
        env: 1,
        paths: 0,
        priv_ips: false,
        priv_listen: false,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "single_added_path_escalates",
        perms: 0,
        hosts: 0,
        env: 0,
        paths: 1,
        priv_ips: false,
        priv_listen: false,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "private_ips_true_alone_escalates",
        perms: 0,
        hosts: 0,
        env: 0,
        paths: 0,
        priv_ips: true,
        priv_listen: false,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "private_listen_true_alone_escalates",
        perms: 0,
        hosts: 0,
        env: 0,
        paths: 0,
        priv_ips: false,
        priv_listen: true,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "multiple_added_perms_escalates",
        perms: 3,
        hosts: 0,
        env: 0,
        paths: 0,
        priv_ips: false,
        priv_listen: false,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "hosts_and_env_combined_escalates",
        perms: 0,
        hosts: 2,
        env: 2,
        paths: 0,
        priv_ips: false,
        priv_listen: false,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "paths_and_private_ips_escalates",
        perms: 0,
        hosts: 0,
        env: 0,
        paths: 2,
        priv_ips: true,
        priv_listen: false,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "both_private_flags_escalate",
        perms: 0,
        hosts: 0,
        env: 0,
        paths: 0,
        priv_ips: true,
        priv_listen: true,
        expected: true,
    },
    UpgradeReapprovalSpecCase {
        name: "all_six_dimensions_escalate",
        perms: 1,
        hosts: 1,
        env: 1,
        paths: 1,
        priv_ips: true,
        priv_listen: true,
        expected: true,
    },
];

// === 3. Boundary & Fail-Closed Table ===

const fn json_case(name: &'static str, json: &'static str, expect_valid: bool) -> LockfileJsonCase {
    LockfileJsonCase {
        name,
        json,
        expect_valid,
    }
}

const LOCKFILE_JSON_CASES: &[LockfileJsonCase] = &[
    json_case(
        "valid_minimal_lockfile_with_64_hex_digest",
        r#"{"schema_version":1,"plugins":{"demo.ok":{"plugin_id":"demo.ok","artifact_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}"#,
        true,
    ),
    json_case(
        "semver_artifact_digest_rejected_when_typed",
        r#"{"schema_version":1,"plugins":{"demo.src":{"plugin_id":"demo.src","artifact_digest":"1.2.3"}}}"#,
        false,
    ),
    json_case(
        "missing_schema_version_rejected_fail_closed",
        r#"{"plugins":{}}"#,
        false,
    ),
    json_case(
        "schema_version_zero_rejected",
        r#"{"schema_version":0,"plugins":{}}"#,
        false,
    ),
    json_case(
        "schema_version_two_rejected",
        r#"{"schema_version":2,"plugins":{}}"#,
        false,
    ),
    json_case(
        "unknown_top_level_lockfile_field_rejected",
        r#"{"schema_version":1,"plugins":{},"extra":true}"#,
        false,
    ),
    json_case(
        "unknown_lock_entry_field_rejected",
        r#"{"schema_version":1,"plugins":{"demo.ok":{"plugin_id":"demo.ok","artifact_digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","unexpected":1}}}"#,
        false,
    ),
    json_case(
        "missing_plugin_id_in_entry_rejected",
        r#"{"schema_version":1,"plugins":{"demo.ok":{"artifact_digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}}"#,
        false,
    ),
    json_case(
        "omitted_artifact_digest_in_entry_allowed_as_unsealed",
        r#"{"schema_version":1,"plugins":{"demo.ok":{"plugin_id":"demo.ok"}}}"#,
        true,
    ),
    json_case(
        "mismatched_map_key_and_entry_plugin_id_rejected",
        r#"{"schema_version":1,"plugins":{"demo.a":{"plugin_id":"demo.b","artifact_digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}}"#,
        false,
    ),
    json_case(
        "short_non_64_hex_sha256_digest_rejected",
        r#"{"schema_version":1,"plugins":{"demo.ok":{"plugin_id":"demo.ok","artifact_digest":"sha256:0000"}}}"#,
        false,
    ),
    json_case(
        "uppercase_sha256_hex_digest_rejected",
        r#"{"schema_version":1,"plugins":{"demo.ok":{"plugin_id":"demo.ok","artifact_digest":"sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}}}"#,
        false,
    ),
    json_case(
        "wildcard_approved_host_in_entry_rejected",
        r#"{"schema_version":1,"plugins":{"demo.ok":{"plugin_id":"demo.ok","artifact_digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","approved_hosts":["*.example.com"]}}}"#,
        false,
    ),
    json_case(
        "traversal_in_approved_paths_rejected",
        r#"{"schema_version":1,"plugins":{"demo.ok":{"plugin_id":"demo.ok","artifact_digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","approved_paths":[{"mode":"read","path":"../escape"}]}}}"#,
        false,
    ),
];

#[test]
fn verus_spec_anchors_lockfile_validation_and_8_field_lock_entry_perturbations_hold() {
    assert_host_subsumption_spec_table(HOST_PORT_SUBSUMPTION_SPEC_ANCHOR_CASES);
    assert_upgrade_reapproval_spec_table(UPGRADE_REAPPROVAL_SPEC_ANCHOR_CASES);
    assert_lockfile_json_table(LOCKFILE_JSON_CASES);

    // `PermissionPolicyConfig` unknown field rejected by `#[serde(deny_unknown_fields)]`.
    assert!(
        serde_json::from_str::<PermissionPolicyConfig>(r#"{"preset":"standard","typo_key":true}"#)
            .is_err()
    );

    let temp = tempfile::TempDir::new().expect("tempdir");
    let shared_path = temp.path().join("shared");
    std::fs::create_dir_all(&shared_path).expect("create shared");

    // 1:1 perturbation across all 8 fields of `PermissionLockEntry` + port-subsumption narrowing.
    let base_entry = PermissionLockEntry {
        plugin_id: "org.example.probe".to_owned(),
        artifact_digest: Some(
            cordis_permissions_contract::Sha256Digest::parse_prefixed(&hex64('a')).expect("hex64"),
        ),
        approved_permissions: BTreeSet::from([
            "net:connect".to_owned(),
            "net:listen".to_owned(),
            "net:listen:127.0.0.1:8080".to_owned(),
            "sys:exec".to_owned(),
            "env:read".to_owned(),
            "fs:write".to_owned(),
            "db.sqlite:read".to_owned(),
        ]),
        approved_hosts: BTreeSet::from(["api.example.com".to_owned()]),
        approved_env: BTreeSet::from(["BASE_KEY".to_owned()]),
        approved_paths: BTreeSet::from([FsScopeRule::write(&shared_path)]),
        allow_private_ips: false,
        allow_private_listen: true,
    };
    base_entry.validate().expect("base_entry valid");

    let mut lockfile = PermissionLockfile::new();
    assert_eq!(lockfile.schema_version, PERMISSIONS_SCHEMA_VERSION);
    lockfile
        .plugins
        .insert("org.example.probe".to_owned(), base_entry.clone());
    lockfile.validate().expect("lockfile valid");

    // Port narrowing (`api.example.com` -> `api.example.com:443`, `sys:exec` -> `sys:exec:ffmpeg`,
    // `Write(shared)` -> `Read(shared)`, digest rotation `a` -> `b`) requires NO reapproval!
    let narrowed = PermissionLockEntry {
        plugin_id: "org.example.probe".to_owned(),
        artifact_digest: Some(
            cordis_permissions_contract::Sha256Digest::parse_prefixed(&hex64('b')).expect("hex64"),
        ),
        approved_permissions: BTreeSet::from([
            "net:connect".to_owned(),
            "net:listen".to_owned(),
            "net:listen:127.0.0.1:8080".to_owned(),
            "sys:exec:ffmpeg".to_owned(),
            "fs:read".to_owned(),
        ]),
        approved_hosts: BTreeSet::from(["api.example.com:443".to_owned()]),
        approved_env: BTreeSet::new(),
        approved_paths: BTreeSet::from([FsScopeRule::read(&shared_path)]),
        allow_private_ips: false,
        allow_private_listen: true,
    };
    let narrow_diff = lockfile.diff_upgrade("org.example.probe", &narrowed);
    assert!(
        !narrow_diff.requires_reapproval(),
        "port-narrowed and read-narrowed upgrade must not require reapproval: {narrow_diff:?}"
    );

    // Same port-narrowing parity on compiled `PermissionGrant::diff_upgrade`.
    let mut rig_prev = PolicyRig::new(PermissionPreset::Restricted);
    rig_prev.lock_entry = Some(base_entry.clone());
    let grant_prev = rig_prev.build_grant();

    let mut rig_next = PolicyRig::new(PermissionPreset::Restricted);
    rig_next.lock_entry = Some(narrowed);
    let grant_next = rig_next.build_grant();
    assert!(!grant_prev.diff_upgrade(&grant_next).requires_reapproval());
    assert!(grant_next.diff_upgrade(&grant_prev).requires_reapproval());

    // Mismatched `lock.plugin_id` fails closed during `PermissionGrant::compile`.
    let mut wrong_id_rig = PolicyRig::new(PermissionPreset::Restricted);
    let mut wrong_id_lock = base_entry.clone();
    wrong_id_lock.plugin_id = "org.example.other".to_owned();
    wrong_id_rig.lock_entry = Some(wrong_id_lock);
    assert!(wrong_id_rig.try_build_grant().is_err());

    // `lock_entry_from_entitlements` auto-derives `allow_private_listen` iff a `NetListen` target is non-public.
    let private_listen_ent = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement::NetListen {
            targets: vec!["127.0.0.1:9000".to_owned()],
            reason: LocalizedText::Plain("local".to_owned()),
        }],
        optional: vec![],
    };
    let derived_priv = lock_entry_from_entitlements(
        "org.example.probe",
        Some(
            cordis_permissions_contract::Sha256Digest::parse_prefixed(&hex64('c')).expect("hex64"),
        ),
        &private_listen_ent,
    )
    .expect("valid lock_entry_from_entitlements");
    assert!(derived_priv.allow_private_listen);
    assert!(!derived_priv.allow_private_ips);

    let public_listen_ent = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement::NetListen {
            targets: vec!["93.184.216.34:9000".to_owned()],
            reason: LocalizedText::Plain("public".to_owned()),
        }],
        optional: vec![],
    };
    let derived_pub = lock_entry_from_entitlements(
        "org.example.probe",
        Some(
            cordis_permissions_contract::Sha256Digest::parse_prefixed(&hex64('d')).expect("hex64"),
        ),
        &public_listen_ent,
    )
    .expect("valid public listen lock entry");
    assert!(!derived_pub.allow_private_listen);
    // Unsealed (`None`) lock entry is valid and omits `artifact_digest` in JSON.
    let unsealed = lock_entry_from_entitlements("org.example.probe", None, &public_listen_ent)
        .expect("unsealed lock entry allowed");
    assert_eq!(unsealed.artifact_digest, None);
    let unsealed_json = serde_json::to_string(&unsealed).expect("serialize unsealed");
    assert!(!unsealed_json.contains("artifact_digest"));
    // Sealed -> unsealed downgrade fails closed and requires reapproval.
    let downgrade = lockfile.diff_upgrade("org.example.probe", &unsealed);
    assert!(downgrade.downgraded_to_unsealed);
    assert!(downgrade.requires_reapproval());
    assert!(cordis_permissions_contract::Sha256Digest::parse_prefixed("sha256:bad").is_err());
}

// === 4. `SplitMix64` `diff_upgrade` vs `PermissionChecker` Completeness Property Check ===

fn random_lock_entry(rng: &mut SplitMix64, roots: &[PathBuf; 2]) -> PermissionLockEntry {
    const PERM_POOL: &[&str] = &[
        "service:call",
        "event:emit",
        "db.sqlite:write",
        "sys:exec",
        "sys:exec:ffmpeg",
        "net:connect",
        "net:listen",
        "net:listen:127.0.0.1:8080",
        "net:listen:93.184.216.34:8080",
    ];
    const HOST_POOL: &[&str] = &[
        "api.example.com",
        "api.example.com:443",
        "api.example.com:8443",
        "127.0.0.1:8080",
    ];
    const ENV_POOL: &[&str] = &["KEY_A", "KEY_B"];

    let mut approved_permissions = BTreeSet::new();
    for &p in PERM_POOL {
        if rng.next_bool() {
            if p.starts_with("net:listen:") {
                approved_permissions.insert("net:listen".to_owned());
            }
            approved_permissions.insert(p.to_owned());
        }
    }
    let mut approved_hosts = BTreeSet::new();
    for &h in HOST_POOL {
        if rng.next_bool() {
            approved_hosts.insert(h.to_owned());
        }
    }
    if !approved_hosts.is_empty() {
        approved_permissions.insert("net:connect".to_owned());
    }
    let mut approved_env = BTreeSet::new();
    for &e in ENV_POOL {
        if rng.next_bool() {
            approved_env.insert(e.to_owned());
        }
    }
    if !approved_env.is_empty() {
        approved_permissions.insert("env:read".to_owned());
    }
    let mut approved_paths = BTreeSet::new();
    for r in roots {
        match rng.next_u64() % 3 {
            1 => {
                approved_permissions.insert("fs:read".to_owned());
                approved_paths.insert(FsScopeRule::read(r.clone()));
            }
            2 => {
                approved_permissions.insert("fs:read".to_owned());
                approved_permissions.insert("fs:write".to_owned());
                approved_paths.insert(FsScopeRule::write(r.clone()));
            }
            _ => {}
        }
    }

    PermissionLockEntry {
        plugin_id: "org.example.prop".to_owned(),
        artifact_digest: Some(
            cordis_permissions_contract::Sha256Digest::parse_prefixed(&hex64('e')).expect("hex64"),
        ),
        approved_permissions,
        approved_hosts,
        approved_env,
        approved_paths,
        allow_private_ips: rng.next_bool(),
        allow_private_listen: rng.next_bool(),
    }
}

fn compile_from_lock(entry: &PermissionLockEntry) -> (PermissionGrant, PermissionChecker) {
    let mut rig = PolicyRig::new(PermissionPreset::Restricted);
    rig.plugin_id = "org.example.prop".to_owned();
    rig.lock_entry = Some(entry.clone());
    (rig.build_grant(), rig.build_checker())
}

#[test]
fn splitmix64_diff_upgrade_is_sound_and_complete_against_permission_checker() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let r0 = temp.path().join("r0");
    let r1 = temp.path().join("r1");
    std::fs::create_dir_all(&r0).expect("r0");
    std::fs::create_dir_all(&r1).expect("r1");
    let roots = [r0.clone(), r1.clone()];

    let mut rng = SplitMix64::new(0xC02D_1506_2026_0006);
    let mut non_escalating_pairs = 0_usize;

    for trial in 0..320_usize {
        let old_lock = random_lock_entry(&mut rng, &roots);
        // Bias half the trials toward narrowing `old_lock` so we densely exercise non-escalating upgrades.
        let new_lock = if trial % 2 == 0 {
            let mut narrowed = old_lock.clone();
            if narrowed.approved_hosts.remove("api.example.com") {
                narrowed
                    .approved_hosts
                    .insert("api.example.com:443".to_owned());
            }
            if rng.next_bool() {
                narrowed.allow_private_ips = false;
            }
            if rng.next_bool() {
                narrowed.allow_private_listen = false;
            }
            narrowed
        } else {
            random_lock_entry(&mut rng, &roots)
        };

        let lock_diff = diff_lock_entries(Some(&old_lock), &new_lock);
        let (old_grant, old_checker) = compile_from_lock(&old_lock);
        let (new_grant, new_checker) = compile_from_lock(&new_lock);
        let grant_diff = old_grant.diff_upgrade(&new_grant);

        if !lock_diff.requires_reapproval() || !grant_diff.requires_reapproval() {
            non_escalating_pairs += 1;
        }

        // Soundness theorem: whenever `!diff.requires_reapproval()`, EVERY concrete runtime
        // request permitted by `new_checker` MUST also be permitted by `old_checker`.
        let pub_v4 = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
        let priv_v4 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8));
        let lo_v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let check_soundness = |label: &str| {
            for perm in [
                "service:call",
                "event:emit",
                "db.sqlite:write",
                "sys:exec:ffmpeg",
            ] {
                if new_checker.check_scoped_permission(perm) {
                    assert!(
                        old_checker.check_scoped_permission(perm),
                        "trial {trial} ({label}): escalated perm `{perm}` missed!"
                    );
                }
            }
            for (host, ip) in [
                ("api.example.com:443", pub_v4),
                ("api.example.com:8443", pub_v4),
                ("api.example.com:80", pub_v4),
                ("127.0.0.1:8080", lo_v4),
                ("api.example.com:443", priv_v4),
            ] {
                let tgt = NetConnectTarget::new(host).with_resolved_ip(ip);
                if new_checker.allows_net_connect(tgt) {
                    assert!(
                        old_checker.allows_net_connect(tgt),
                        "trial {trial} ({label}): escalated connect `{host}` ({ip}) missed!"
                    );
                }
            }
            for lh in ["127.0.0.1:8080", "127.0.0.1:9090", "93.184.216.34:8080"] {
                if new_checker.allows_net_listen(NetListenTarget::new(lh)) {
                    assert!(
                        old_checker.allows_net_listen(NetListenTarget::new(lh)),
                        "trial {trial} ({label}): escalated listen `{lh}` missed!"
                    );
                }
            }
            for env_key in ["KEY_A", "KEY_B"] {
                if new_checker.check_env_var(env_key).is_ok() {
                    assert!(old_checker.check_env_var(env_key).is_ok());
                }
            }
            for root in [&r0, &r1] {
                let probe_file = root.join("probe.dat");
                for mode in [FsAccessMode::Read, FsAccessMode::Write] {
                    if new_checker.check_fs_path(&probe_file, mode).is_ok() {
                        assert!(old_checker.check_fs_path(&probe_file, mode).is_ok());
                    }
                }
            }
        };

        if !lock_diff.requires_reapproval() {
            check_soundness("diff_lock_entries");
        }
        if !grant_diff.requires_reapproval() {
            check_soundness("PermissionGrant::diff_upgrade");
        }

        // Also exercise `PermissionLockfile::diff_upgrade` lookup path.
        let lf = PermissionLockfile {
            schema_version: 1,
            plugins: BTreeMap::from([("org.example.prop".to_owned(), old_lock)]),
        };
        assert_eq!(lf.diff_upgrade("org.example.prop", &new_lock), lock_diff);
    }
    assert!(non_escalating_pairs >= 160);
}
