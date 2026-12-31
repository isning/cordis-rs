//! L1 internal structure tests for `CompiledHostRuleSet`, `is_permission_denied_in_set`,
//! `SharedPermissionRules::compile`, and `PermissionPolicyInterner`.

use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Barrier};

use super::*;

// === 1. Runner & Rig ===

struct HostRuleSetCase {
    name: &'static str,
    rules: &'static [&'static str],
    query_host: &'static str,
    query_port: Option<u16>,
    query_ip: Option<IpAddr>,
    expect_allow: bool,
    expect_deny: bool,
    expect_ip_allow: bool,
    expect_ip_deny: bool,
}

fn assert_host_rule_set_table(cases: &[HostRuleSetCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let raw = UncompiledPermissionRules {
            granted_hosts: c.rules.iter().copied().map(str::to_owned).collect(),
            denied_hosts: c.rules.iter().copied().map(str::to_owned).collect(),
            ..Default::default()
        };
        let compiled = SharedPermissionRules::compile(raw)
            .unwrap_or_else(|e| panic!("case [{}] compile failed: {e}", c.name));

        let allow = compiled
            .compiled_granted_hosts()
            .matches_allow(c.query_host, c.query_port);
        let deny = compiled
            .compiled_denied_hosts()
            .matches_deny(c.query_host, c.query_port);
        if allow != c.expect_allow || deny != c.expect_deny {
            failures.push(format!(
                "case [{}] host=({}, {:?}): expected (allow={}, deny={}) got ({allow}, {deny})",
                c.name, c.query_host, c.query_port, c.expect_allow, c.expect_deny
            ));
        }
        if let Some(ip) = c.query_ip {
            let ip_allow = compiled
                .compiled_granted_hosts()
                .matches_ip_allow(ip, c.query_port);
            let ip_deny = compiled
                .compiled_denied_hosts()
                .matches_ip_deny(ip, c.query_port);
            if ip_allow != c.expect_ip_allow || ip_deny != c.expect_ip_deny {
                failures.push(format!(
                    "case [{}] ip=({ip}, {:?}): expected (ip_allow={}, ip_deny={}) got ({ip_allow}, {ip_deny})",
                    c.name, c.query_port, c.expect_ip_allow, c.expect_ip_deny
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "HostRuleSetCase failures:\n{}",
        failures.join("\n")
    );
}

struct DenialSetCase {
    name: &'static str,
    denied: &'static [&'static str],
    candidate: &'static str,
    expect_denied: bool,
}

fn assert_denial_set_table(cases: &[DenialSetCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let set: BTreeSet<String> = c.denied.iter().copied().map(str::to_owned).collect();
        let actual = is_permission_denied_in_set(&set, c.candidate);
        if actual != c.expect_denied {
            failures.push(format!(
                "case [{}]: denied={:?} candidate={} expected={} got={actual}",
                c.name, c.denied, c.candidate, c.expect_denied
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "DenialSetCase failures:\n{}",
        failures.join("\n")
    );
}

// === 2. Positive & Single-Field Perturbation Table ===

const HOST_RULE_SET_CASES: &[HostRuleSetCase] = &[
    HostRuleSetCase {
        name: "portless_domain_matches_specific_and_portless",
        rules: &["api.example.com"],
        query_host: "api.example.com",
        query_port: Some(443),
        query_ip: None,
        expect_allow: true,
        expect_deny: true,
        expect_ip_allow: false,
        expect_ip_deny: false,
    },
    HostRuleSetCase {
        name: "port_scoped_domain_matches_exact_port_only_for_allow",
        rules: &["api.example.com:8443", "api.example.com:443"],
        query_host: "api.example.com",
        query_port: Some(8443),
        query_ip: None,
        expect_allow: true,
        expect_deny: true,
        expect_ip_allow: false,
        expect_ip_deny: false,
    },
    HostRuleSetCase {
        name: "port_scoped_domain_blocks_portless_deny_probe_but_not_allow",
        rules: &["api.example.com:8443"],
        query_host: "api.example.com",
        query_port: None,
        query_ip: None,
        expect_allow: false,
        expect_deny: true,
        expect_ip_allow: false,
        expect_ip_deny: false,
    },
    HostRuleSetCase {
        name: "portless_rule_supersedes_earlier_specific_port_in_same_bucket",
        rules: &["93.184.216.34:443", "93.184.216.34"],
        query_host: "93.184.216.34",
        query_port: Some(8080),
        query_ip: Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
        expect_allow: true,
        expect_deny: true,
        expect_ip_allow: true,
        expect_ip_deny: true,
    },
    HostRuleSetCase {
        name: "ipv4_mapped_ipv6_canonicalizes_into_ipv4_bucket",
        rules: &["[::ffff:127.0.0.1]:8080"],
        query_host: "127.0.0.1",
        query_port: Some(8080),
        query_ip: Some(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 1))),
        expect_allow: true,
        expect_deny: true,
        expect_ip_allow: true,
        expect_ip_deny: true,
    },
];

const fn deny_case(
    name: &'static str,
    denied: &'static [&'static str],
    candidate: &'static str,
    expect_denied: bool,
) -> DenialSetCase {
    DenialSetCase {
        name,
        denied,
        candidate,
        expect_denied,
    }
}

const DENIAL_SET_CASES: &[DenialSetCase] = &[
    deny_case("empty_set_never_denies", &[], "fs:read", false),
    deny_case(
        "exact_leaf_denial_matches",
        &["service:call"],
        "service:call",
        true,
    ),
    deny_case(
        "colon_ancestor_sys_exec_dominates_concrete_binary",
        &["sys:exec"],
        "sys:exec:/usr/bin/git",
        true,
    ),
    deny_case(
        "top_namespace_dominates_action_and_scope",
        &["service"],
        "service:call:db.query",
        true,
    ),
    deny_case(
        "non_colon_prefix_never_aliases_sibling",
        &["service:call"],
        "service:caller",
        false,
    ),
    deny_case(
        "fs_read_denial_dominates_fs_write_and_scoped_write",
        &["fs:read"],
        "fs:write:/tmp/out",
        true,
    ),
    deny_case(
        "fs_write_denial_does_not_dominate_fs_read",
        &["fs:write"],
        "fs:read",
        false,
    ),
    deny_case(
        "net_connect_denial_dominates_net_http_and_net_https",
        &["net:connect"],
        "net:https:api.example.com:443",
        true,
    ),
    deny_case(
        "net_https_denial_does_not_dominate_net_http",
        &["net:https"],
        "net:http",
        false,
    ),
    deny_case(
        "non_colon_prefix_does_not_dominate_sibling_identifier",
        &["service:call"],
        "service:callx",
        false,
    ),
    deny_case(
        "fs_read_denial_dominates_unscoped_and_scoped_fs_write",
        &["fs:read"],
        "fs:write",
        true,
    ),
    deny_case(
        "unrelated_denial_does_not_dominate_fs_write",
        &["env:read"],
        "fs:write",
        false,
    ),
    deny_case(
        "net_connect_denial_dominates_unscoped_net_http_but_not_net_listen",
        &["net:connect"],
        "net:listen",
        false,
    ),
];

#[test]
fn compiled_host_rule_set_and_denial_lattice_tables_hold() {
    assert_host_rule_set_table(HOST_RULE_SET_CASES);
    assert_denial_set_table(DENIAL_SET_CASES);

    let base = UncompiledPermissionRules {
        preset: PermissionPreset::Standard,
        granted_permissions: BTreeSet::from(["service:call".to_owned()]),
        denied_permissions: BTreeSet::from(["env:read".to_owned()]),
        granted_hosts: BTreeSet::from(["api.example.com:443".to_owned()]),
        denied_hosts: BTreeSet::from(["bad.example.com".to_owned()]),
        granted_env: BTreeSet::from(["PUBLIC_KEY".to_owned()]),
        granted_paths: BTreeSet::new(),
        granted_write_paths: BTreeSet::new(),
        allow_private_net: true,
        allow_private_listen: false,
    };
    let rules_a = SharedPermissionRules::compile(base.clone()).expect("compile base");
    let rules_b = SharedPermissionRules::compile(base.clone()).expect("compile clone");
    assert_eq!(rules_a, rules_b);

    let mut ha = DefaultHasher::new();
    let mut hb = DefaultHasher::new();
    rules_a.hash(&mut ha);
    rules_b.hash(&mut hb);
    assert_eq!(ha.finish(), hb.finish());
    assert_eq!(rules_a.preset(), PermissionPreset::Standard);
    assert!(rules_a.allow_private_net());
    assert!(!rules_a.allow_private_listen());
}

// === 3. Boundary & Fail-Closed Table ===

#[test]
fn compiled_host_rules_reject_wildcards_and_malformed_hosts_fail_closed() {
    let bad_inputs: &[(&str, &[&str], &[&str])] = &[
        ("wildcard_granted_host", &["*.example.com"], &[]),
        ("wildcard_denied_host", &[], &["api.*.example.com"]),
        ("port_zero_granted_host", &["api.example.com:0"], &[]),
        ("malformed_bracket_host", &["[api.example.com]:443"], &[]),
    ];
    for (name, g_hosts, d_hosts) in bad_inputs {
        let raw = UncompiledPermissionRules {
            granted_hosts: g_hosts.iter().copied().map(str::to_owned).collect(),
            denied_hosts: d_hosts.iter().copied().map(str::to_owned).collect(),
            ..Default::default()
        };
        assert!(
            SharedPermissionRules::compile(raw).is_err(),
            "case [{name}] must fail closed"
        );
    }

    // Policy & lockfile fail-closed validation across malformed allow/deny/env/host/path inputs.
    let overlong_env = "A".repeat(257);
    let bad_policy_fields: &[(&str, &str)] = &[
        ("allow", "   "),
        ("allow", "fs:*"),
        ("deny", ""),
        ("deny", "net:*"),
        ("allow_hosts", "*.bad.com"),
        ("allow_hosts", "bad.com:0"),
        ("allow_hosts", "[::1]:0"),
        ("allow_hosts", "[::1]:+80"),
        ("allow_hosts", "xn---.com"),
        ("allow_hosts", "bad host!.com"),
        ("deny_hosts", "*.bad.com"),
        ("deny_hosts", "bad.com:0"),
        ("allow_env", ""),
        ("allow_env", " KEY "),
        ("allow_env", "K*"),
        ("allow_env", "K\n"),
        ("allow_env", "K\u{202E}"),
        ("allow_env", &overlong_env),
    ];
    for (idx, (field, val)) in bad_policy_fields.iter().enumerate() {
        let mut bad_pol = PermissionPolicyConfig::default();
        match *field {
            "allow" => _ = bad_pol.allow.insert((*val).to_owned()),
            "deny" => _ = bad_pol.deny.insert((*val).to_owned()),
            "allow_hosts" => _ = bad_pol.allow_hosts.insert((*val).to_owned()),
            "deny_hosts" => _ = bad_pol.deny_hosts.insert((*val).to_owned()),
            "allow_env" => _ = bad_pol.allow_env.insert((*val).to_owned()),
            _ => unreachable!(),
        }
        assert!(
            PermissionGrant::compile(
                "org.example.badpol",
                &PermissionEntitlements::default(),
                None,
                &bad_pol,
                None,
            )
            .is_err(),
            "bad policy #{idx} ({field}={val:?}) must fail closed"
        );
    }
    // Exact 256-byte env variable name is accepted at the upper identifier boundary.
    assert!(
        PermissionGrant::compile(
            "org.example.maxenv",
            &PermissionEntitlements::default(),
            None,
            &PermissionPolicyConfig {
                allow_env: BTreeSet::from(["A".repeat(256)]),
                ..Default::default()
            },
            None,
        )
        .is_ok()
    );

    // `check_permission`, `check_net_listen`, and `check_net_connect` structured `Result` paths.
    let grant = PermissionGrant::compile(
        "org.example.check",
        &PermissionEntitlements::default(),
        None,
        &PermissionPolicyConfig {
            preset: PermissionPreset::Restricted,
            allow: BTreeSet::from([
                "net:connect".to_owned(),
                "net:http".to_owned(),
                "net:listen".to_owned(),
                "net:listen:localhost:8080".to_owned(),
                "net:listen:127.0.0.1:8080".to_owned(),
                "net:listen:93.184.216.34:8080".to_owned(),
                "sys:exec".to_owned(),
            ]),
            deny: BTreeSet::from([
                "env:read".to_owned(),
                "net:listen:93.184.216.34:9090".to_owned(),
            ]),
            allow_hosts: BTreeSet::from(["api.example.com:443".to_owned()]),
            deny_hosts: BTreeSet::from([
                "93.184.216.99".to_owned(),
                "denied.example.com".to_owned(),
            ]),
            ..Default::default()
        },
        None,
    )
    .expect("compile check grant");
    let checker = PermissionChecker::new(grant);

    assert!(
        checker
            .check_permission("")
            .unwrap_err()
            .to_string()
            .contains("empty or wildcard")
    );
    assert!(
        checker
            .check_permission("sys:*")
            .unwrap_err()
            .to_string()
            .contains("empty or wildcard")
    );
    assert!(checker.check_permission("env:read").is_err());
    assert!(checker.check_permission("net:https").is_ok());
    assert!(checker.check_permission("net:http").is_ok());
    assert!(checker.check_permission("sys:exec:/usr/bin/git").is_ok());
    assert!(
        checker
            .check_permission("net:listen:93.184.216.34:8080")
            .is_ok()
    );
    assert!(checker.check_permission("custom.ns:missing").is_err());

    assert!(
        checker
            .check_net_listen(NetListenTarget::new("93.184.216.34").with_port(0))
            .is_err()
    );
    assert!(checker.check_net_listen(NetListenTarget::new("")).is_err());
    assert!(
        checker
            .check_net_listen(NetListenTarget::new("93.184.216.34:8080").with_port(8081))
            .is_err()
    );
    assert!(
        checker
            .check_net_listen(NetListenTarget::new("93.184.216.34:9090"))
            .is_err()
    );
    assert!(
        checker
            .check_net_listen(NetListenTarget::new("127.0.0.1:8080"))
            .is_err()
    );
    assert!(
        checker
            .check_net_listen(NetListenTarget::new("93.184.216.34:8080"))
            .is_ok()
    );
    assert!(
        checker
            .check_net_listen(NetListenTarget::new("93.184.216.34:7070"))
            .is_err()
    );

    assert!(
        checker
            .check_net_connect(NetConnectTarget::new("api.example.com").with_port(0))
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(NetConnectTarget::new(""))
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(NetConnectTarget::new("api.example.com:443").with_port(8443))
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com:443")
                    .with_resolved_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            )
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com:443")
                    .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 99))),
            )
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(NetConnectTarget::new("localhost:443"))
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(NetConnectTarget::new("denied.example.com:443"))
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(NetConnectTarget::new("other.example.com:443"))
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com")
                    .with_https(true)
                    .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
            )
            .is_ok()
    );

    // Scoped `net:https`, `net:http`, `net:connect`, `net:listen`, `fs:read`, `fs:write`, `is_domain_active`.
    assert!(checker.check_scoped_permission("net:https:api.example.com:443"));
    assert!(!checker.check_scoped_permission("net:http:api.example.com:80"));
    assert!(!checker.check_domain_scope("net:connect", "evil.example.com:443"));
    assert!(!checker.check_domain_scope("net:http", "evil.example.com:80"));
    assert!(checker.check_scoped_permission("net:listen:93.184.216.34:8080"));
    assert!(!checker.check_domain_scope("env:read", "BLOCKED_ENV"));
    assert!(checker.check_env_var("UNLISTED_ENV").is_err());
    assert!(!checker.is_domain_active(""));
    assert!(!checker.is_domain_active("net:*"));
    assert!(!checker.is_domain_active("too:many:colons"));
    assert!(checker.is_domain_active("net:https"));
    // Three independent `is_private_host` triggers in `eval_net_listen` when `allow_private_listen = false`.
    for priv_target in [
        NetListenTarget::new("localhost:8080"),
        NetListenTarget::new("127.0.0.1:8080"),
        NetListenTarget::new("93.184.216.34:8080")
            .with_resolved_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)),
    ] {
        let err = checker.check_net_listen(priv_target).unwrap_err();
        assert!(
            err.to_string().contains("net:private"),
            "expected net:private error, got {err}"
        );
    }
    // Outbound host clearing when `net:connect` OR both `net:http` + `net:https` are denied.
    for deny_set in [
        BTreeSet::from(["net:connect".to_owned()]),
        BTreeSet::from(["net:http".to_owned(), "net:https".to_owned()]),
    ] {
        let cleared = PermissionGrant::compile(
            "org.example.cleared",
            &PermissionEntitlements::default(),
            None,
            &PermissionPolicyConfig {
                allow_hosts: BTreeSet::from(["api.example.com:443".to_owned()]),
                deny: deny_set,
                ..Default::default()
            },
            None,
        )
        .expect("compile cleared");
        assert!(cleared.granted_hosts().is_empty());
    }
    for probe_host in [
        "[::1]",
        "[::1]:bad",
        "::1",
        "fe80::1%eth0",
        "0127.0.0.1:443",
        "مثال.إختبار:443",
    ] {
        assert!(!checker.allows_net_connect(NetConnectTarget::new(probe_host)));
    }
    let long_scope = format!("custom.ns:{}", "a".repeat(260));
    assert!(!checker.check_scoped_permission(&long_scope));

    // `check_net_listen` with explicit `net:listen` domain deny and resolved-IP listen deny.
    let listen_deny_grant = PermissionGrant::compile(
        "org.example.ldeny",
        &PermissionEntitlements::default(),
        None,
        &PermissionPolicyConfig {
            allow: BTreeSet::from(["net:listen:93.184.216.34:8080".to_owned()]),
            deny: BTreeSet::from(["net:listen".to_owned()]),
            ..Default::default()
        },
        None,
    )
    .expect("compile ldeny");
    assert!(
        PermissionChecker::new(listen_deny_grant)
            .check_net_listen(NetListenTarget::new("93.184.216.34:8080"))
            .is_err()
    );

    let listen_ip_deny_grant = PermissionGrant::compile(
        "org.example.lipdeny",
        &PermissionEntitlements::default(),
        None,
        &PermissionPolicyConfig {
            allow: BTreeSet::from([
                "net:listen".to_owned(),
                "net:listen:listen.example.com:8080".to_owned(),
            ]),
            deny: BTreeSet::from(["net:listen:93.184.216.77:8080".to_owned()]),
            ..Default::default()
        },
        None,
    )
    .expect("compile lipdeny");
    assert!(
        PermissionChecker::new(listen_ip_deny_grant)
            .check_net_listen(
                NetListenTarget::new("listen.example.com:8080")
                    .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 77))),
            )
            .is_err()
    );

    // `lock_entry_from_entitlements` all-variant coverage + error guards & `PermissionLockEntry::validate` errors.
    let temp = tempfile::TempDir::new().expect("tempdir");
    let abs_write = temp.path().join("abs_write");
    std::fs::create_dir_all(&abs_write).expect("abs_write");
    let rich_ent = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement::NetConnect {
                targets: vec!["api.example.com:443".to_owned()],
                reason: LocalizedText::default(),
                allow_private_ips: true,
            },
            PermissionRequirement::FsRead {
                targets: vec!["data".to_owned()],
                reason: LocalizedText::default(),
            },
            PermissionRequirement::FsWrite {
                targets: vec![abs_write.to_str().unwrap().to_owned()],
                reason: LocalizedText::default(),
            },
            PermissionRequirement::EnvRead {
                targets: vec!["APP_ENV".to_owned()],
                reason: LocalizedText::default(),
            },
            PermissionRequirement::SysExec {
                targets: vec!["git".to_owned()],
                reason: LocalizedText::default(),
            },
            PermissionRequirement::Custom {
                targets: vec!["db.sqlite:admin".to_owned()],
                reason: LocalizedText::default(),
            },
        ],
        optional: vec![],
    };
    let digest = Some(
        cordis_permissions_contract::Sha256Digest::parse_prefixed(&format!(
            "sha256:{}",
            "a".repeat(64)
        ))
        .expect("valid digest"),
    );
    assert!(lock_entry_from_entitlements("Bad.Id", digest, &rich_ent).is_err());
    let mut bad_ver_ent = rich_ent.clone();
    bad_ver_ent.schema_version = 2;
    assert!(lock_entry_from_entitlements("org.example.ok", digest, &bad_ver_ent).is_err());
    let rich_lock =
        lock_entry_from_entitlements("org.example.ok", digest, &rich_ent).expect("rich lock");
    assert!(rich_lock.allow_private_ips);

    // Trusted preset compiling `rich_ent` with absolute `FsWrite` target.
    let std_grant = PermissionGrant::compile(
        "org.example.ok",
        &rich_ent,
        None,
        &PermissionPolicyConfig {
            preset: PermissionPreset::Trusted,
            ..Default::default()
        },
        None,
    )
    .expect("compile trusted rich_ent");
    assert!(std_grant.granted_write_paths().contains(&abs_write));
    let std_checker = PermissionChecker::new(std_grant);
    assert!(std_checker.check_scoped_permission(&format!("fs:read:{}", abs_write.display())));
    assert!(std_checker.check_scoped_permission(&format!("fs:write:{}", abs_write.display())));
    let outside_ungranted = temp.path().join("outside_ungranted");
    std::fs::create_dir_all(&outside_ungranted).expect("outside_ungranted");
    assert!(!std_checker.check_domain_scope("fs:read", outside_ungranted.to_str().unwrap()));
    assert!(!std_checker.check_domain_scope("fs:write", outside_ungranted.to_str().unwrap()));

    let mut bad_id_lock = rich_lock.clone();
    bad_id_lock.plugin_id = "Bad.Id".to_owned();
    assert!(bad_id_lock.validate().is_err());

    let mut bad_perm_lock = rich_lock.clone();
    bad_perm_lock.approved_permissions.insert("fs:*".to_owned());
    assert!(bad_perm_lock.validate().is_err());

    let mut bad_lf = PermissionLockfile::new();
    bad_lf
        .plugins
        .insert("Bad.Key".to_owned(), rich_lock.clone());
    assert!(bad_lf.validate().is_err());

    // `diff_lock_entries` subsuming `net:connect` via non-empty `approved_hosts`.
    let mut prev_hosts_only = PermissionLockEntry {
        plugin_id: "org.example.ok".to_owned(),
        artifact_digest: digest,
        approved_hosts: BTreeSet::from(["api.example.com:443".to_owned()]),
        ..Default::default()
    };
    let mut next_with_connect = prev_hosts_only.clone();
    next_with_connect
        .approved_permissions
        .insert("net:connect".to_owned());
    assert!(!diff_lock_entries(Some(&prev_hosts_only), &next_with_connect).requires_reapproval());
    prev_hosts_only.approved_hosts.clear();

    let mut bad_host_lock = rich_lock.clone();
    bad_host_lock.approved_hosts.insert("*.bad".to_owned());
    assert!(bad_host_lock.validate().is_err());

    let mut bad_env_lock = rich_lock.clone();
    bad_env_lock.approved_env.insert(String::new());
    assert!(bad_env_lock.validate().is_err());

    let mut bad_path_lock = rich_lock;
    bad_path_lock.approved_paths.insert(FsScopeRule::read(".."));
    assert!(bad_path_lock.validate().is_err());

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let mut non_utf8_lock = PermissionLockEntry {
            plugin_id: "org.example.ok".to_owned(),
            artifact_digest: digest,
            ..Default::default()
        };
        non_utf8_lock
            .approved_paths
            .insert(FsScopeRule::read(Path::new(OsStr::from_bytes(
                b"/tmp/bad_\xff",
            ))));
        assert!(non_utf8_lock.validate().is_err());

        let loop1 = temp.path().join("loop1");
        let loop2 = temp.path().join("loop2");
        std::os::unix::fs::symlink(&loop2, &loop1).unwrap();
        std::os::unix::fs::symlink(&loop1, &loop2).unwrap();
        assert!(
            SharedPermissionRules::compile(UncompiledPermissionRules {
                granted_write_paths: BTreeSet::from([loop1.clone()]),
                ..Default::default()
            })
            .is_err()
        );
        for rule in [FsScopeRule::read(&loop1), FsScopeRule::write(&loop1)] {
            assert!(
                PermissionGrant::compile(
                    "org.example.loop",
                    &PermissionEntitlements::default(),
                    None,
                    &PermissionPolicyConfig {
                        allow_paths: BTreeSet::from([rule]),
                        ..Default::default()
                    },
                    None,
                )
                .is_err()
            );
        }
    }
}

// === 4. Concurrency / Interner Deduplication & Reclamation Probes ===

#[test]
fn restricted_slot_reuse_and_multithreaded_interner_reclaim_all_buckets() {
    let g1 = PermissionGrant::restricted_deny_all("plugin.one", None);
    let g2 = PermissionGrant::restricted_deny_all("plugin.two", None);
    assert!(
        g1.shares_rules_with(&g2),
        "restricted_deny_all must share process-wide EMPTY_RESTRICTED_RULES_SLOT"
    );

    let interner = PermissionPolicyInterner::new();
    // Drive > 64 unique profiles to exercise watermark sweep and deterministic drop cleanup.
    let mut held = Vec::new();
    for idx in 0..80_u32 {
        let raw = UncompiledPermissionRules {
            granted_env: BTreeSet::from([format!("KEY_{idx}")]),
            ..Default::default()
        };
        let rules = SharedPermissionRules::compile(raw).expect("compile rules");
        held.push(interner.intern(rules));
    }
    assert_eq!(interner.live_entry_count(), 80);
    assert!(interner.total_slot_count() >= 80);
    assert!(interner.bucket_count() > 0);
    drop(held);
    assert_eq!(interner.live_entry_count(), 0);
    assert_eq!(interner.total_slot_count(), 0);
    assert_eq!(interner.bucket_count(), 0);

    // 8-thread concurrent intern + clone + drop stress without deadlock or leaked weak slots.
    let barrier = Arc::new(Barrier::new(8));
    std::thread::scope(|s| {
        for tid in 0..8_usize {
            let interner = Arc::clone(&interner);
            let barrier = Arc::clone(&barrier);
            s.spawn(move || {
                barrier.wait();
                for round in 0..64_usize {
                    let profile_id = (tid + round) % 12;
                    let policy = PermissionPolicyConfig {
                        preset: PermissionPreset::Standard,
                        allow_env: BTreeSet::from([format!("SHARED_{profile_id}")]),
                        ..Default::default()
                    };
                    let grant = interner
                        .compile_grant(
                            format!("plugin.t{tid}.r{round}"),
                            &PermissionEntitlements::default(),
                            None,
                            &policy,
                            None,
                        )
                        .expect("compile interned grant");
                    assert!(
                        grant
                            .granted_env()
                            .contains(&format!("SHARED_{profile_id}"))
                    );
                }
            });
        }
    });
    assert_eq!(interner.live_entry_count(), 0);
    assert_eq!(interner.total_slot_count(), 0);
    assert_eq!(interner.bucket_count(), 0);
}
