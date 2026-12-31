//! Network protocol orthogonality (`net:https` vs `net:http` vs `net:connect`),
//! SSRF & `O(1)` host/IP indexing, sentinel-free scoped capability checking,
//! `[L0-VERUS:P1]` `permission_dominates_bytes` spec anchor, and zero-allocation
//! warm lookup probes.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use cordis_permissions::{
    CallerPermissionCheck, FsScopeRule, LocalizedText, NetConnectTarget, NetListenTarget,
    PermissionEntitlements, PermissionError, PermissionPolicyConfig, PermissionPreset,
    PermissionRequirement, PluginAuthority, host_rule_matches, normalize_host,
    normalize_permission_id, normalize_permission_id_cow, parse_host_rule,
    permission_dominates_bytes,
};
use support::PolicyRig;

// === 1. Runner & Rig ===

struct CountingAlloc;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` while counting allocations on the armed thread.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = COUNTING_ACTIVE.try_with(|active| {
            if active.get() {
                let _ = THREAD_ALLOCS.try_with(|c| c.set(c.get() + 1));
            }
        });
        // SAFETY: Forwarded verbatim to `System::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarded verbatim to `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

fn measure_allocations<R>(f: impl FnOnce() -> R) -> (usize, R) {
    COUNTING_ACTIVE.with(|a| a.set(false));
    THREAD_ALLOCS.with(|c| c.set(0));
    COUNTING_ACTIVE.with(|a| a.set(true));
    let out = f();
    COUNTING_ACTIVE.with(|a| a.set(false));
    (THREAD_ALLOCS.with(Cell::get), out)
}

struct DominanceSpecCase {
    name: &'static str,
    rule: &'static [u8],
    candidate: &'static [u8],
    expected: bool,
}

fn assert_dominance_spec_table(cases: &[DominanceSpecCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let actual = permission_dominates_bytes(c.rule, c.candidate);
        if actual != c.expected {
            failures.push(format!(
                "case [{}]: rule={:?} candidate={:?} expected={} got={actual}",
                c.name,
                std::str::from_utf8(c.rule),
                std::str::from_utf8(c.candidate),
                c.expected
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "PERMISSION_DOMINANCE_SPEC_ANCHOR_CASES failures:\n{}",
        failures.join("\n")
    );
}

struct NetConnectCase {
    name: &'static str,
    preset: PermissionPreset,
    allow_hosts: &'static [&'static str],
    deny_hosts: &'static [&'static str],
    deny: &'static [&'static str],
    allow_private_net: bool,
    allow_private_listen: bool,
    host: &'static str,
    port: Option<u16>,
    resolved_ip: Option<IpAddr>,
    is_https: Option<bool>,
    expect_allowed: bool,
    expect_denied_perm: Option<&'static str>,
}

fn assert_net_connect_table(cases: &[NetConnectCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let mut rig = PolicyRig::new(c.preset);
        rig.policy.allow_hosts = c.allow_hosts.iter().copied().map(str::to_owned).collect();
        rig.policy.deny_hosts = c.deny_hosts.iter().copied().map(str::to_owned).collect();
        rig.policy.deny = c.deny.iter().copied().map(str::to_owned).collect();
        rig.policy.allow_private_net = c.allow_private_net;
        rig.policy.allow_private_listen = c.allow_private_listen;
        let checker = rig.build_checker();

        let target = NetConnectTarget {
            host: c.host,
            port: c.port,
            resolved_ip: c.resolved_ip,
            is_https: c.is_https,
        };
        let bool_res = checker.allows_net_connect(target);
        let res = checker.check_net_connect(target);
        if bool_res != res.is_ok() {
            failures.push(format!(
                "case [{}]: allows_net_connect={bool_res} != check_net_connect.is_ok()={}",
                c.name,
                res.is_ok()
            ));
        }
        if res.is_ok() != c.expect_allowed {
            failures.push(format!(
                "case [{}]: expected allowed={} got {res:?}",
                c.name, c.expect_allowed
            ));
        }
        if let (Err(PermissionError::Denied { permission, .. }), Some(expected_perm)) =
            (&res, c.expect_denied_perm)
            && permission != expected_perm
        {
            failures.push(format!(
                "case [{}]: expected denied permission `{expected_perm}`, got `{permission}`",
                c.name
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "NetConnectCase failures:\n{}",
        failures.join("\n")
    );
}

struct ScopedCheckCase {
    name: &'static str,
    preset: PermissionPreset,
    allow: &'static [&'static str],
    deny: &'static [&'static str],
    allow_hosts: &'static [&'static str],
    allow_env: &'static [&'static str],
    query_scoped: &'static str,
    query_domain_scope: Option<(&'static str, &'static str)>,
    expect_scoped: bool,
    expect_domain_scope: Option<bool>,
}

fn assert_scoped_check_table(cases: &[ScopedCheckCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let mut rig = PolicyRig::new(c.preset);
        rig.policy.allow = c.allow.iter().copied().map(str::to_owned).collect();
        rig.policy.deny = c.deny.iter().copied().map(str::to_owned).collect();
        rig.policy.allow_hosts = c.allow_hosts.iter().copied().map(str::to_owned).collect();
        rig.policy.allow_env = c.allow_env.iter().copied().map(str::to_owned).collect();
        let grant = rig.build_grant();
        let checker = rig.build_checker();
        let auth = PluginAuthority::from_grant(grant);

        let got_scoped = checker.check_scoped_permission(c.query_scoped);
        if got_scoped != c.expect_scoped {
            failures.push(format!(
                "case [{}]: check_scoped_permission({:?}) expected={} got={got_scoped}",
                c.name, c.query_scoped, c.expect_scoped
            ));
        }
        let caller_ok = auth.has_permission("org.example.probe", c.query_scoped);
        if caller_ok != c.expect_scoped {
            failures.push(format!(
                "case [{}]: CallerPermissionCheck::has_permission mismatch ({caller_ok} vs {})",
                c.name, c.expect_scoped
            ));
        }
        if auth.has_permission("org.other.spoof", c.query_scoped) {
            failures.push(format!(
                "case [{}]: mismatched caller_plugin_id must always return false",
                c.name
            ));
        }
        if let (Some((dom, sc)), Some(exp_ds)) = (c.query_domain_scope, c.expect_domain_scope) {
            let got_ds = checker.check_domain_scope(dom, sc);
            if got_ds != exp_ds {
                failures.push(format!(
                    "case [{}]: check_domain_scope({dom:?}, {sc:?}) expected={exp_ds} got={got_ds}",
                    c.name
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "ScopedCheckCase failures:\n{}",
        failures.join("\n")
    );
}

// === 2. Positive & Single-Field Perturbation Table ===

const PERMISSION_DOMINANCE_SPEC_ANCHOR_CASES: &[DominanceSpecCase] = &[
    DominanceSpecCase {
        name: "reflexive_service_call",
        rule: b"service:call",
        candidate: b"service:call",
        expected: true,
    },
    DominanceSpecCase {
        name: "colon_ancestor_service_dominates_call",
        rule: b"service",
        candidate: b"service:call",
        expected: true,
    },
    DominanceSpecCase {
        name: "colon_ancestor_sys_exec_dominates_target",
        rule: b"sys:exec",
        candidate: b"sys:exec:/usr/bin/git",
        expected: true,
    },
    DominanceSpecCase {
        name: "non_colon_prefix_service_call_vs_caller",
        rule: b"service:call",
        candidate: b"service:caller",
        expected: false,
    },
    DominanceSpecCase {
        name: "fs_read_dominates_fs_write",
        rule: b"fs:read",
        candidate: b"fs:write",
        expected: true,
    },
    DominanceSpecCase {
        name: "fs_read_dominates_scoped_fs_write",
        rule: b"fs:read",
        candidate: b"fs:write:/data/out",
        expected: true,
    },
    DominanceSpecCase {
        name: "fs_write_does_not_dominate_fs_read",
        rule: b"fs:write",
        candidate: b"fs:read",
        expected: false,
    },
    DominanceSpecCase {
        name: "fs_read_does_not_dominate_fs_writer_typo",
        rule: b"fs:read",
        candidate: b"fs:writer",
        expected: false,
    },
    DominanceSpecCase {
        name: "net_connect_dominates_net_http",
        rule: b"net:connect",
        candidate: b"net:http",
        expected: true,
    },
    DominanceSpecCase {
        name: "net_connect_dominates_net_https",
        rule: b"net:connect",
        candidate: b"net:https",
        expected: true,
    },
    DominanceSpecCase {
        name: "net_connect_dominates_scoped_net_http",
        rule: b"net:connect",
        candidate: b"net:http:api.example.com:80",
        expected: true,
    },
    DominanceSpecCase {
        name: "net_connect_dominates_scoped_net_https",
        rule: b"net:connect",
        candidate: b"net:https:api.example.com:443",
        expected: true,
    },
    DominanceSpecCase {
        name: "net_https_does_not_dominate_net_http",
        rule: b"net:https",
        candidate: b"net:http",
        expected: false,
    },
    DominanceSpecCase {
        name: "net_http_does_not_dominate_net_connect",
        rule: b"net:http",
        candidate: b"net:connect",
        expected: false,
    },
];

const NET_CONNECT_FUNCTIONAL_CASES: &[NetConnectCase] = &[
    // Protocol orthogonality (`net:https` vs `net:http` vs `net:connect`)
    NetConnectCase {
        name: "https_denied_blocks_tls_with_net_https_permission_name",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com:80", "api.example.com:443"],
        deny_hosts: &[],
        deny: &["net:https"],
        allow_private_net: false,
        allow_private_listen: false,
        host: "api.example.com:443",
        port: None,
        resolved_ip: None,
        is_https: Some(true),
        expect_allowed: false,
        expect_denied_perm: Some("net:https"),
    },
    NetConnectCase {
        name: "https_denied_still_permits_plaintext_http_on_port_80",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com:80", "api.example.com:443"],
        deny_hosts: &[],
        deny: &["net:https"],
        allow_private_net: false,
        allow_private_listen: false,
        host: "api.example.com",
        port: None,
        resolved_ip: None,
        is_https: Some(false),
        expect_allowed: true,
        expect_denied_perm: None,
    },
    NetConnectCase {
        name: "http_denied_blocks_plaintext_with_net_http_but_permits_tls",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com:80", "api.example.com:443"],
        deny_hosts: &[],
        deny: &["net:http"],
        allow_private_net: false,
        allow_private_listen: false,
        host: "api.example.com",
        port: None,
        resolved_ip: None,
        is_https: Some(true),
        expect_allowed: true,
        expect_denied_perm: None,
    },
    NetConnectCase {
        name: "http_denied_reports_net_http_on_plaintext_connect",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com:80"],
        deny_hosts: &[],
        deny: &["net.http"],
        allow_private_net: false,
        allow_private_listen: false,
        host: "api.example.com:80",
        port: None,
        resolved_ip: None,
        is_https: Some(false),
        expect_allowed: false,
        expect_denied_perm: Some("net:http"),
    },
    NetConnectCase {
        name: "parent_net_connect_deny_dominates_both_http_and_https",
        preset: PermissionPreset::Trusted,
        allow_hosts: &["api.example.com:80", "api.example.com:443"],
        deny_hosts: &[],
        deny: &["net:connect"],
        allow_private_net: false,
        allow_private_listen: false,
        host: "api.example.com:80",
        port: None,
        resolved_ip: None,
        is_https: Some(false),
        expect_allowed: false,
        expect_denied_perm: Some("net:http"),
    },
    NetConnectCase {
        name: "scheme_agnostic_unlisted_host_reports_net_connect",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com:443"],
        deny_hosts: &[],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: false,
        host: "unlisted.example.com:443",
        port: None,
        resolved_ip: None,
        is_https: None,
        expect_allowed: false,
        expect_denied_perm: Some("net:connect"),
    },
    // `deny_hosts`, `allow_private_net`, and `allow_private_listen` single-field perturbations
    NetConnectCase {
        name: "deny_hosts_overrides_allow_hosts",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com"],
        deny_hosts: &["api.example.com:443"],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: false,
        host: "API.EXAMPLE.COM.",
        port: Some(443),
        resolved_ip: None,
        is_https: Some(true),
        expect_allowed: false,
        expect_denied_perm: Some("net:https"),
    },
    NetConnectCase {
        name: "private_ip_blocked_when_only_allow_private_listen_is_true",
        preset: PermissionPreset::Standard,
        allow_hosts: &["127.0.0.1:8080"],
        deny_hosts: &[],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: true,
        host: "127.0.0.1:8080",
        port: None,
        resolved_ip: None,
        is_https: Some(false),
        expect_allowed: false,
        expect_denied_perm: Some("net:private"),
    },
    NetConnectCase {
        name: "private_ip_allowed_when_allow_private_net_flipped_true",
        preset: PermissionPreset::Standard,
        allow_hosts: &["127.0.0.1:8080"],
        deny_hosts: &[],
        deny: &[],
        allow_private_net: true,
        allow_private_listen: false,
        host: "127.0.0.1:8080",
        port: None,
        resolved_ip: None,
        is_https: Some(false),
        expect_allowed: true,
        expect_denied_perm: None,
    },
];

const SCOPED_FUNCTIONAL_CASES: &[ScopedCheckCase] = &[
    ScopedCheckCase {
        name: "restricted_denies_ipc_by_default",
        preset: PermissionPreset::Restricted,
        allow: &[],
        deny: &[],
        allow_hosts: &[],
        allow_env: &[],
        query_scoped: "service:call",
        query_domain_scope: Some(("service:call", "math.add")),
        expect_scoped: false,
        expect_domain_scope: Some(false),
    },
    ScopedCheckCase {
        name: "standard_grants_ipc_domain_and_concrete_scopes",
        preset: PermissionPreset::Standard,
        allow: &[],
        deny: &[],
        allow_hosts: &[],
        allow_env: &[],
        query_scoped: "service.call:math.add",
        query_domain_scope: Some(("event.emit", "chat/message")),
        expect_scoped: true,
        expect_domain_scope: Some(true),
    },
    ScopedCheckCase {
        name: "scoped_deny_blocks_target_while_keeping_sibling_target_alive",
        preset: PermissionPreset::Standard,
        allow: &[],
        deny: &["service:call:admin.drop"],
        allow_hosts: &[],
        allow_env: &[],
        query_scoped: "service:call:admin.drop",
        query_domain_scope: Some(("service:call", "public.echo")),
        expect_scoped: false,
        expect_domain_scope: Some(true),
    },
    ScopedCheckCase {
        name: "scoped_env_and_net_delegate_to_concrete_allowlists",
        preset: PermissionPreset::Standard,
        allow: &[],
        deny: &[],
        allow_hosts: &["api.example.com:443"],
        allow_env: &["API_TOKEN"],
        query_scoped: "env:read:API_TOKEN",
        query_domain_scope: Some(("net:https", "api.example.com:443")),
        expect_scoped: true,
        expect_domain_scope: Some(true),
    },
    ScopedCheckCase {
        name: "custom_namespace_permission_granted_only_when_allowed",
        preset: PermissionPreset::Standard,
        allow: &["db.sqlite:write"],
        deny: &[],
        allow_hosts: &[],
        allow_env: &[],
        query_scoped: "db.sqlite:write",
        query_domain_scope: Some(("db.sqlite:write", "users_table")),
        expect_scoped: true,
        expect_domain_scope: Some(true),
    },
];

// === 3. Boundary & Fail-Closed Table ===

const NET_CONNECT_BOUNDARY_CASES: &[NetConnectCase] = &[
    NetConnectCase {
        name: "ipv4_mapped_ipv6_loopback_blocked_without_private_net",
        preset: PermissionPreset::Standard,
        allow_hosts: &["127.0.0.1:8080"],
        deny_hosts: &[],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: false,
        host: "[::ffff:127.0.0.1]:8080",
        port: None,
        resolved_ip: None,
        is_https: None,
        expect_allowed: false,
        expect_denied_perm: Some("net:private"),
    },
    NetConnectCase {
        name: "dns_rebinding_public_hostname_to_cloud_metadata_ip_blocked",
        preset: PermissionPreset::Standard,
        allow_hosts: &["rebind.example.com:443"],
        deny_hosts: &[],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: false,
        host: "rebind.example.com:443",
        port: None,
        resolved_ip: Some(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))),
        is_https: Some(true),
        expect_allowed: false,
        expect_denied_perm: Some("net:private"),
    },
    NetConnectCase {
        name: "resolved_ip_matching_denied_hosts_ip_blocked_even_for_allowed_domain",
        preset: PermissionPreset::Standard,
        allow_hosts: &["cdn.example.com:443"],
        deny_hosts: &["93.184.216.34:443"],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: false,
        host: "cdn.example.com:443",
        port: None,
        resolved_ip: Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
        is_https: Some(true),
        expect_allowed: false,
        expect_denied_perm: Some("net:https"),
    },
    NetConnectCase {
        name: "port_zero_rejected_fail_closed",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com"],
        deny_hosts: &[],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: false,
        host: "api.example.com",
        port: Some(0),
        resolved_ip: None,
        is_https: None,
        expect_allowed: false,
        expect_denied_perm: Some("net:connect"),
    },
    NetConnectCase {
        name: "conflicting_host_port_and_target_port_rejected",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com"],
        deny_hosts: &[],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: false,
        host: "api.example.com:443",
        port: Some(8443),
        resolved_ip: None,
        is_https: Some(true),
        expect_allowed: false,
        expect_denied_perm: Some("net:https"),
    },
    NetConnectCase {
        name: "empty_and_userinfo_smuggling_hosts_rejected",
        preset: PermissionPreset::Standard,
        allow_hosts: &["api.example.com"],
        deny_hosts: &[],
        deny: &[],
        allow_private_net: false,
        allow_private_listen: false,
        host: "api.example.com%2f@evil.example",
        port: None,
        resolved_ip: None,
        is_https: Some(true),
        expect_allowed: false,
        expect_denied_perm: Some("net:https"),
    },
];

const SCOPED_BOUNDARY_CASES: &[ScopedCheckCase] = &[
    ScopedCheckCase {
        name: "wildcard_star_sentinel_rejected_even_under_trusted_preset",
        preset: PermissionPreset::Trusted,
        allow: &["service:call"],
        deny: &[],
        allow_hosts: &[],
        allow_env: &[],
        query_scoped: "*",
        query_domain_scope: Some(("service:call", "*")),
        expect_scoped: false,
        expect_domain_scope: Some(false),
    },
    ScopedCheckCase {
        name: "empty_permission_and_empty_scope_rejected_fail_closed",
        preset: PermissionPreset::Trusted,
        allow: &["service:call"],
        deny: &[],
        allow_hosts: &[],
        allow_env: &[],
        query_scoped: "",
        query_domain_scope: Some(("service:call", "")),
        expect_scoped: false,
        expect_domain_scope: Some(false),
    },
    ScopedCheckCase {
        name: "trailing_colon_empty_scope_rejected_in_scoped_permission",
        preset: PermissionPreset::Standard,
        allow: &["service:call"],
        deny: &[],
        allow_hosts: &[],
        allow_env: &[],
        query_scoped: "service:call:",
        query_domain_scope: Some(("", "math.add")),
        expect_scoped: false,
        expect_domain_scope: Some(false),
    },
];

#[test]
fn verus_dominance_spec_anchor_and_all_9_policy_field_perturbations_hold() {
    assert_dominance_spec_table(PERMISSION_DOMINANCE_SPEC_ANCHOR_CASES);
    assert_net_connect_table(NET_CONNECT_FUNCTIONAL_CASES);
    assert_net_connect_table(NET_CONNECT_BOUNDARY_CASES);
    assert_scoped_check_table(SCOPED_FUNCTIONAL_CASES);
    assert_scoped_check_table(SCOPED_BOUNDARY_CASES);

    // Explicit `Trusted` preset entitlement auto-grant vs `SysExec`/`NetListen` concrete target exclusion.
    let temp = tempfile::TempDir::new().expect("tempdir");
    let shared_dir = temp.path().join("shared_ro");
    std::fs::create_dir_all(&shared_dir).expect("create shared_ro");
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement::NetConnect {
                targets: vec!["api.trusted.example:443".to_owned()],
                reason: LocalizedText::Plain("api".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement::EnvRead {
                targets: vec!["TRUSTED_ENV".to_owned()],
                reason: LocalizedText::Plain("env".to_owned()),
            },
            PermissionRequirement::FsRead {
                targets: vec![shared_dir.to_str().unwrap().to_owned()],
                reason: LocalizedText::Plain("fs".to_owned()),
            },
            PermissionRequirement::NetListen {
                targets: vec!["93.184.216.34:8080".to_owned()],
                reason: LocalizedText::Plain("listen".to_owned()),
            },
            PermissionRequirement::SysExec {
                targets: vec!["git".to_owned()],
                reason: LocalizedText::Plain("exec".to_owned()),
            },
        ],
        optional: vec![],
    };
    let mut trusted_rig = PolicyRig::new(PermissionPreset::Trusted);
    trusted_rig.entitlements = entitlements;
    let trusted_checker = trusted_rig.build_checker();
    assert!(
        trusted_checker
            .allows_net_connect(NetConnectTarget::new("api.trusted.example:443").with_https(true))
    );
    assert!(trusted_checker.check_env_var("TRUSTED_ENV").is_ok());
    assert!(!trusted_checker.allows_net_listen(NetListenTarget::new("93.184.216.34:8080")));
    assert!(!trusted_checker.check_domain_scope("sys:exec", "git"));

    // Inbound listen + raw socket IP helpers (`allows_net_listen`, `allows_outbound_ip`, `allows_net_listen_ip`)
    let mut sock_rig = PolicyRig::new(PermissionPreset::Standard);
    sock_rig.policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: BTreeSet::from(["net.listen:127.0.0.1:8080".to_owned()]),
        deny: BTreeSet::new(),
        allow_hosts: BTreeSet::from(["93.184.216.34:443".to_owned()]),
        deny_hosts: BTreeSet::from(["8.8.8.8".to_owned()]),
        allow_env: BTreeSet::new(),
        allow_paths: BTreeSet::from([FsScopeRule::read(shared_dir)]),
        allow_private_net: false,
        allow_private_listen: true,
    };
    let sock_checker = sock_rig.build_checker();
    assert!(sock_checker.has_usable_outbound_ip_grant());
    assert!(sock_checker.has_usable_listen_ip_grant());
    assert!(sock_checker.allows_outbound_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443));
    assert!(!sock_checker.allows_outbound_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 0));
    assert!(sock_checker.is_outbound_ip_denied(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), Some(53)));
    assert!(sock_checker.allows_net_listen(NetListenTarget::new("[::ffff:127.0.0.1]:8080")));
    assert!(sock_checker.allows_net_listen_ip(
        IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 1)),
        Some(8080)
    ));
    assert!(!sock_checker.allows_net_listen_ip(IpAddr::V4(Ipv4Addr::LOCALHOST), Some(9090)));

    assert_eq!(normalize_permission_id("sys.exec: git "), "sys:exec:git");
    assert!(matches!(
        normalize_permission_id_cow("fs.read"),
        std::borrow::Cow::Borrowed("fs:read")
    ));
    assert_eq!(normalize_host("[::1%eth0]:8080"), "[::1]:8080");
    assert_eq!(
        parse_host_rule("API.EXAMPLE.COM.:443"),
        Some(("api.example.com".to_owned(), Some(443)))
    );
    assert!(host_rule_matches("api.example.com", "api.example.com:8443"));
}

// === 4. Zero-Allocation Warm Hot-Path Probe ===

#[test]
fn warm_host_and_scoped_permission_lookups_allocate_zero_heap_bytes() {
    let mut rig = PolicyRig::new(PermissionPreset::Standard);
    rig.policy.allow_hosts = BTreeSet::from([
        "edge-1_v2.svc.example.com:8443".to_owned(),
        "93.184.216.34:443".to_owned(),
    ]);
    rig.policy.deny = BTreeSet::from(["fs:write".to_owned(), "net:http".to_owned()]);
    let checker = rig.build_checker();
    let pub_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

    // Warm thread-local state once before arming `CountingAlloc`.
    let _ = checker.allows_net_connect(
        NetConnectTarget::new("edge-1_v2.svc.example.com:8443").with_https(true),
    );

    let (allocs, ()) = measure_allocations(|| {
        assert!(
            checker
                .check_net_connect(
                    NetConnectTarget::new("edge-1_v2.svc.example.com:8443").with_https(true)
                )
                .is_ok()
        );
        assert!(!checker.allows_net_connect(
            NetConnectTarget::new("edge-1_v2.svc.example.com:80").with_https(false)
        ));
        assert!(!checker.allows_net_connect(
            NetConnectTarget::new("unlisted.example.com:443").with_https(true)
        ));
        assert!(checker.allows_outbound_ip(pub_ip, 443));
        assert!(!checker.allows_outbound_ip(pub_ip, 80));
        assert!(checker.check_domain_scope("service:call", "db.query"));
        assert!(!checker.check_domain_scope("service:call", "*"));
        assert!(!checker.check_domain_scope("service:call", ""));
        assert!(checker.check_scoped_permission("service:call"));
        assert!(!checker.check_scoped_permission("*"));
        assert!(!checker.check_scoped_permission(""));
        assert!(!checker.is_domain_active("fs:write"));
    });
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations on warm O(1) permission checks, got {allocs}"
    );
}
