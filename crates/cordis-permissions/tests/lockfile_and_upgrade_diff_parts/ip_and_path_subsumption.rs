//! Path-mode subsumption and `CompiledHostRuleSet` IP usability boundaries.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};

use cordis_permissions::{
    FsScopeRule, PermissionChecker, PermissionGrant, PermissionLockEntry, PermissionPolicyInterner,
    SharedPermissionRules, UncompiledPermissionRules, diff_lock_entries,
};

use super::compile_from_lock;

#[test]
fn path_subsumption_and_ip_usability_boundaries_hold() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let r0 = temp.path().join("sub_r0");
    let r1 = temp.path().join("sub_r1");
    std::fs::create_dir_all(&r0).expect("r0");
    std::fs::create_dir_all(&r1).expect("r1");
    let digest = Some(
        cordis_permissions_contract::Sha256Digest::parse_prefixed(&format!(
            "sha256:{}",
            "c".repeat(64)
        ))
        .expect("valid digest"),
    );

    let mk_entry = |perms: &[&str], paths: Vec<FsScopeRule>| PermissionLockEntry {
        plugin_id: "org.example.prop".to_owned(),
        artifact_digest: digest,
        approved_permissions: perms.iter().copied().map(str::to_owned).collect(),
        approved_paths: paths.into_iter().collect(),
        ..Default::default()
    };
    let prev_fw = mk_entry(&["fs:write"], vec![]);
    let req_fr = mk_entry(&["fs:read"], vec![]);
    let prev_path_ro = mk_entry(&[], vec![FsScopeRule::read(&r0)]);
    let req_path_rw = mk_entry(&[], vec![FsScopeRule::write(&r0)]);
    let req_path_r1 = mk_entry(&[], vec![FsScopeRule::read(&r1)]);
    assert!(!diff_lock_entries(Some(&prev_fw), &req_fr).requires_reapproval());
    assert!(!diff_lock_entries(Some(&prev_path_ro), &req_fr).requires_reapproval());
    assert!(diff_lock_entries(Some(&prev_path_ro), &req_path_rw).requires_reapproval());
    assert!(!diff_lock_entries(Some(&req_path_rw), &prev_path_ro).requires_reapproval());
    assert!(diff_lock_entries(Some(&prev_path_ro), &req_path_r1).requires_reapproval());

    let (g_ro, _) = compile_from_lock(&prev_path_ro);
    let (g_rw, _) = compile_from_lock(&req_path_rw);
    assert!(g_ro.diff_upgrade(&g_rw).requires_reapproval());
    assert!(!g_rw.diff_upgrade(&g_ro).requires_reapproval());
    assert!(!g_rw.diff_upgrade(&g_rw).requires_reapproval());

    // `CompiledHostRules` & `PermissionChecker` IP usability, denial, and listen/connect boundaries.
    let pub_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
    let priv_ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));

    let empty_checker = PermissionChecker::new(PermissionGrant::restricted_deny_all(
        "org.example.empty",
        None,
    ));
    assert!(!empty_checker.has_usable_outbound_ip_grant());
    assert!(!empty_checker.has_usable_listen_ip_grant());
    assert!(!empty_checker.is_outbound_ip_denied(pub_ip, Some(443)));

    // `UncompiledPermissionRules`: IP host without `net:connect` permission or fully shadowed by portless/exact deny.
    let interner = PermissionPolicyInterner::new();
    let star_rules = SharedPermissionRules::compile(UncompiledPermissionRules {
        granted_permissions: BTreeSet::from(["net:*".to_owned(), "service:call:*".to_owned()]),
        ..Default::default()
    })
    .expect("compile star_rules");
    let star_checker = PermissionChecker::new(PermissionGrant::from_slot(
        "org.example.star",
        None,
        interner.intern(star_rules),
    ));
    assert!(!star_checker.is_domain_active("net:*"));
    assert!(!star_checker.check_scoped_permission("service:call:*"));
    let no_perm_rules = SharedPermissionRules::compile(UncompiledPermissionRules {
        granted_hosts: BTreeSet::from(["93.184.216.34:443".to_owned()]),
        ..Default::default()
    })
    .expect("compile no_perm_rules");
    let no_perm_checker = PermissionChecker::new(PermissionGrant::from_slot(
        "org.example.noperm",
        None,
        interner.intern(no_perm_rules),
    ));
    assert!(!no_perm_checker.has_usable_outbound_ip_grant());

    let h_priv = &["10.0.0.7:443"][..];
    let h_pub = &["93.184.216.34"][..];
    let h_pub_80 = &["93.184.216.34:80"][..];
    let h_pub_443 = &["93.184.216.34:443"][..];
    for (g_hosts, d_hosts, allow_priv, expected_usable) in [
        (h_priv, &[][..], false, false),
        (h_priv, &[][..], true, true),
        (h_pub, h_pub_80, false, true),
        (h_pub, h_pub, false, false),
        (h_pub_443, h_pub_443, false, false),
    ] {
        let rules = SharedPermissionRules::compile(UncompiledPermissionRules {
            granted_permissions: BTreeSet::from(["net:connect".to_owned()]),
            granted_hosts: g_hosts.iter().copied().map(str::to_owned).collect(),
            denied_hosts: d_hosts.iter().copied().map(str::to_owned).collect(),
            allow_private_net: allow_priv,
            ..Default::default()
        })
        .expect("compile outbound matrix");
        let chk = PermissionChecker::new(PermissionGrant::from_slot(
            "org.example.out",
            None,
            interner.intern(rules),
        ));
        assert_eq!(chk.has_usable_outbound_ip_grant(), expected_usable);
        assert_eq!(chk.allows_outbound_ip(priv_ip, 443), allow_priv);
    }

    // Listen IP usability & `allows_net_listen_ip` blocked independently by `denied_hosts` OR `denied_listen`.
    let l_lo = "net:listen:127.0.0.1:8080";
    let l_pub = "net:listen:93.184.216.34:8080";
    for (d_perms, d_hosts, allow_priv_l, target_rule, expect_usable) in [
        (&[][..], &[][..], false, l_lo, false),
        (&[][..], &[][..], true, l_lo, true),
        (&[l_pub][..], &[][..], false, l_pub, false),
        (&[][..], &["93.184.216.34:8080"][..], false, l_pub, false),
    ] {
        let rules = SharedPermissionRules::compile(UncompiledPermissionRules {
            granted_permissions: BTreeSet::from(["net:listen".to_owned(), target_rule.to_owned()]),
            denied_permissions: d_perms.iter().copied().map(str::to_owned).collect(),
            denied_hosts: d_hosts.iter().copied().map(str::to_owned).collect(),
            allow_private_listen: allow_priv_l,
            ..Default::default()
        })
        .expect("compile listen matrix");
        let chk = PermissionChecker::new(PermissionGrant::from_slot(
            "org.example.lis",
            None,
            interner.intern(rules),
        ));
        assert_eq!(chk.has_usable_listen_ip_grant(), expect_usable);
        if target_rule.ends_with("93.184.216.34:8080") {
            assert_eq!(chk.allows_net_listen_ip(pub_ip, Some(8080)), expect_usable);
        }
    }
}
