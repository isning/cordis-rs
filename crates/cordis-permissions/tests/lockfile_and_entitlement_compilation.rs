//! Forward invariant tests for permission lockfile defaults, reserved
//! namespaces, preset grants, and entitlement compilation.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use cordis_permissions::{
    ContainerDirs, FsAccessMode, FsScopeRule, LocalizedText, NetConnectTarget, NetListenTarget,
    PERMISSIONS_SCHEMA_VERSION, PermissionChecker, PermissionEntitlements, PermissionGrant,
    PermissionLockEntry, PermissionLockfile, PermissionPolicyConfig, PermissionPreset,
    PermissionRequirement, RESERVED_PERMISSION_NAMESPACES, is_reserved_permission_namespace,
    lock_entry_from_entitlements, validate_custom_permission_id,
};

fn test_dirs(label: &str) -> ContainerDirs {
    let base = std::env::temp_dir().join(format!("cordis-perm-compile-{label}"));
    ContainerDirs {
        data_dir: base.join("data"),
        cache_dir: base.join("cache"),
        tmp_dir: base.join("tmp"),
    }
}

#[test]
fn lockfile_default_uses_current_schema_version() {
    let lock = PermissionLockfile::default();
    assert_eq!(lock.schema_version, PERMISSIONS_SCHEMA_VERSION);
    assert_eq!(lock.schema_version, 1);
}

#[test]
fn service_event_js_namespaces_are_reserved() {
    for ns in ["service", "event", "js"] {
        assert!(RESERVED_PERMISSION_NAMESPACES.contains(&ns));
        assert!(is_reserved_permission_namespace(ns));
        assert!(is_reserved_permission_namespace(&format!("{ns}.sub")));
        assert!(validate_custom_permission_id(&format!("{ns}:call")).is_err());
        assert!(validate_custom_permission_id(&format!("{ns}.sub:action")).is_err());
    }
}

#[test]
fn standard_and_trusted_presets_grant_event_query_and_waterfall() {
    for preset in [PermissionPreset::Standard, PermissionPreset::Trusted] {
        let policy = PermissionPolicyConfig {
            preset,
            ..Default::default()
        };
        let grant = PermissionGrant::compile(
            "org.example.events",
            &PermissionEntitlements::default(),
            None,
            &policy,
            test_dirs("presets"),
        )
        .expect("compile grant");
        let checker = PermissionChecker::new(grant);
        assert!(checker.check_permission("event:emit").is_ok());
        assert!(checker.check_permission("event:subscribe").is_ok());
        assert!(checker.check_permission("event:query").is_ok());
        assert!(checker.check_permission("event:waterfall").is_ok());
    }
}

#[test]
fn lockfile_write_path_grants_both_fs_read_and_fs_write() {
    let root = std::env::temp_dir().join(format!("cordis-perm-write-path-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&root);
    let lock = PermissionLockEntry {
        plugin_id: "org.example.fs".to_owned(),
        approved_paths: BTreeSet::from([FsScopeRule::write(root.clone())]),
        ..Default::default()
    };
    let grant = PermissionGrant::compile(
        "org.example.fs",
        &PermissionEntitlements::default(),
        Some(&lock),
        &PermissionPolicyConfig::default(),
        test_dirs("write-path"),
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);
    assert!(checker.check_permission("fs:read").is_ok());
    assert!(checker.check_permission("fs:write").is_ok());
    assert!(checker.check_fs_path(&root, FsAccessMode::Read).is_ok());
    assert!(checker.check_fs_path(&root, FsAccessMode::Write).is_ok());
}

#[test]
fn lock_entry_from_entitlements_sets_allow_private_listen_for_loopback_targets() {
    let entitlements = PermissionEntitlements {
        required: vec![PermissionRequirement::NetListen {
            targets: vec!["127.0.0.1:8080".to_owned()],
            reason: LocalizedText::Plain("local webhook".to_owned()),
        }],
        ..Default::default()
    };
    let lock = lock_entry_from_entitlements("org.example.listen", "sha256:abc", &entitlements);
    assert!(lock.allow_private_listen);

    let grant = PermissionGrant::compile(
        "org.example.listen",
        &entitlements,
        Some(&lock),
        &PermissionPolicyConfig::default(),
        test_dirs("loopback"),
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);
    assert!(
        checker
            .check_net_listen(NetListenTarget {
                host: "127.0.0.1",
                port: Some(8080),
                resolved_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            })
            .is_ok()
    );
}

#[test]
fn allow_hosts_and_approved_hosts_grant_net_connect_unless_denied() {
    // Via policy.allow_hosts
    let mut policy = PermissionPolicyConfig::default();
    policy.allow_hosts.insert("93.184.216.34:443".to_owned());
    let grant = PermissionGrant::compile(
        "org.example.net1",
        &PermissionEntitlements::default(),
        None,
        &policy,
        test_dirs("allow-hosts"),
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);
    assert!(checker.check_permission("net:connect").is_ok());

    // Via lock.approved_hosts
    let lock = PermissionLockEntry {
        plugin_id: "org.example.net2".to_owned(),
        approved_hosts: BTreeSet::from(["93.184.216.34:443".to_owned()]),
        ..Default::default()
    };
    let grant2 = PermissionGrant::compile(
        "org.example.net2",
        &PermissionEntitlements::default(),
        Some(&lock),
        &PermissionPolicyConfig::default(),
        test_dirs("approved-hosts"),
    )
    .expect("compile grant");
    let checker2 = PermissionChecker::new(grant2);
    assert!(checker2.check_permission("net:connect").is_ok());

    // Explicit deny still wins
    let mut denied_policy = policy.clone();
    denied_policy.deny.insert("net:connect".to_owned());
    let grant3 = PermissionGrant::compile(
        "org.example.net3",
        &PermissionEntitlements::default(),
        Some(&PermissionLockEntry {
            plugin_id: "org.example.net3".to_owned(),
            approved_hosts: BTreeSet::from(["93.184.216.34:443".to_owned()]),
            ..Default::default()
        }),
        &denied_policy,
        test_dirs("denied-hosts"),
    )
    .expect("compile grant");
    let checker3 = PermissionChecker::new(grant3);
    assert!(checker3.check_permission("net:connect").is_err());
}

#[test]
fn trusted_preset_compiles_concrete_required_fs_net_and_env_targets() {
    let base = std::env::temp_dir().join(format!("cordis-perm-trusted-{}", std::process::id()));
    let read_dir = base.join("ro");
    let write_dir = base.join("rw");
    std::fs::create_dir_all(&read_dir).unwrap();
    std::fs::create_dir_all(&write_dir).unwrap();

    let entitlements = PermissionEntitlements {
        required: vec![
            PermissionRequirement::FsRead {
                targets: vec![read_dir.to_string_lossy().into_owned()],
                reason: LocalizedText::Plain("read config".to_owned()),
            },
            PermissionRequirement::FsWrite {
                targets: vec![write_dir.to_string_lossy().into_owned()],
                reason: LocalizedText::Plain("write state".to_owned()),
            },
            PermissionRequirement::NetConnect {
                targets: vec!["api.example.com:443".to_owned()],
                allow_private_ips: false,
                reason: LocalizedText::Plain("call api".to_owned()),
            },
            PermissionRequirement::EnvRead {
                targets: vec!["APP_MODE".to_owned()],
                reason: LocalizedText::Plain("read mode".to_owned()),
            },
        ],
        ..Default::default()
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Trusted,
        ..Default::default()
    };
    let grant = PermissionGrant::compile(
        "org.example.trusted",
        &entitlements,
        None,
        &policy,
        test_dirs("trusted"),
    )
    .expect("compile trusted grant");
    let checker = PermissionChecker::new(grant);
    assert!(checker.check_fs_path(&read_dir, FsAccessMode::Read).is_ok());
    assert!(checker.check_fs_path(&read_dir, FsAccessMode::Write).is_err());
    assert!(checker.check_fs_path(&write_dir, FsAccessMode::Read).is_ok());
    assert!(checker.check_fs_path(&write_dir, FsAccessMode::Write).is_ok());
    assert!(checker.check_env_var("APP_MODE").is_ok());
    assert!(checker.check_env_var("UNLISTED_SECRET").is_err());
    assert!(
        checker
            .check_net_connect(NetConnectTarget {
                host: "api.example.com",
                port: Some(443),
                resolved_ip: Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
                is_https: Some(true),
            })
            .is_ok()
    );
    let _ = PathBuf::from("ok");
}
