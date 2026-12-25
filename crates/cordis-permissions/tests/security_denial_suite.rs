//! Comprehensive security permission-denial suite covering filesystem traversal
//! & symlink escape, SSRF private/metadata IPs (including IPv4-mapped IPv6,
//! NAT64, Teredo), env secret leaks, policy precedence (`deny > allow > lock > preset`),
//! lockfile & grant upgrade privilege escalation blocking, JS ModuleLoader
//! escape, and custom permission namespace squatting.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use cordis_permissions::{
    CallerPermissionCheck, ContainerDirs, FsAccessMode, FsScopeRule, LocalizedText,
    NetConnectTarget, NetListenTarget, PermissionChecker, PermissionDefinition,
    PermissionEntitlements, PermissionError, PermissionGrant, PermissionLevel,
    PermissionLockEntry, PermissionLockfile, PermissionPolicyConfig, PermissionPreset,
    PermissionRequirement, lock_entry_from_entitlements, normalize_permission_id,
};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for TempDirGuard {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn unique_sandbox_dirs(label: &str) -> (TempDirGuard, ContainerDirs) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = std::env::temp_dir().join(format!("cordis-sec-{label}-{pid}-{nanos}-{seq}"));
    let dirs = ContainerDirs {
        data_dir: base.join("data"),
        cache_dir: base.join("cache"),
        tmp_dir: base.join("tmp"),
    };
    std::fs::create_dir_all(&dirs.data_dir).unwrap();
    std::fs::create_dir_all(&dirs.cache_dir).unwrap();
    std::fs::create_dir_all(&dirs.tmp_dir).unwrap();
    (TempDirGuard(base), dirs)
}

#[test]
fn sec_01_fs_path_traversal_and_symlink_escape_denied() {
    let (base, dirs) = unique_sandbox_dirs("fs");
    let grant = PermissionGrant::compile(
        "plugin.fs.test",
        &PermissionEntitlements::default(),
        None,
        &PermissionPolicyConfig::default(),
        dirs.clone(),
    )
    .expect("compile restricted grant");
    let checker = PermissionChecker::new(grant);

    // Scoped container dirs are allowed.
    assert!(
        checker
            .check_fs_path(&dirs.data_dir.join("state.db"), FsAccessMode::Write)
            .is_ok()
    );
    assert!(
        checker
            .check_fs_path(&dirs.cache_dir.join("idx.bin"), FsAccessMode::Read)
            .is_ok()
    );

    // Direct host read & `..` traversal are denied.
    assert!(matches!(
        checker.check_fs_path(std::path::Path::new("/etc/passwd"), FsAccessMode::Read),
        Err(PermissionError::Denied { .. })
    ));
    let traversal = dirs.data_dir.join("../../../etc/passwd");
    assert!(matches!(
        checker.check_fs_path(&traversal, FsAccessMode::Read),
        Err(PermissionError::Denied { .. })
    ));

    // Symlink placed inside data_dir pointing to /etc/passwd MUST be blocked.
    #[cfg(unix)]
    {
        let evil_link = dirs.data_dir.join("escape_link");
        std::os::unix::fs::symlink("/etc/passwd", &evil_link).unwrap();
        assert!(matches!(
            checker.check_fs_path(&evil_link, FsAccessMode::Read),
            Err(PermissionError::Denied { .. })
        ));
    }

    drop(base);
}

#[test]
fn sec_02_net_ssrf_metadata_and_unlisted_host_denied() {
    let (base, dirs) = unique_sandbox_dirs("net");
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        ..PermissionPolicyConfig::default()
    };
    policy.allow_hosts.insert("api.example.com".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.net.test",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    // Public IP for allowlisted host succeeds.
    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com")
                    .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)))
            )
            .is_ok()
    );

    // Unlisted external host denied.
    assert!(matches!(
        checker.check_net_connect(
            NetConnectTarget::new("evil.attacker.com")
                .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)))
        ),
        Err(PermissionError::Denied { .. })
    ));

    // DNS rebinding / SSRF to cloud metadata, loopback, RFC1918, IPv6 loopback denied.
    for ssrf_ip in [
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        assert!(
            matches!(
                checker.check_net_connect(
                    NetConnectTarget::new("api.example.com").with_resolved_ip(ssrf_ip)
                ),
                Err(PermissionError::Denied { .. })
            ),
            "SSRF IP {ssrf_ip} must be denied"
        );
    }

    // Non-IPv6 `%` truncation and bracketed non-IPv6 hosts MUST be rejected.
    assert!(matches!(
        checker.check_net_connect(NetConnectTarget::new("api.example.com%2f@evil.com")),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));
    assert!(matches!(
        checker.check_net_connect(NetConnectTarget::new("[api.example.com]:443")),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));

    // IPv4-mapped IPv6 metadata MUST be blocked as net:private.
    let v4_mapped_meta: IpAddr = "::ffff:169.254.169.254".parse().unwrap();
    assert!(matches!(
        checker.check_net_connect(
            NetConnectTarget::new("api.example.com").with_resolved_ip(v4_mapped_meta)
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));

    // Scheme-aware net:http deny blocks HTTP while allowing HTTPS.
    let mut http_deny_policy = policy.clone();
    http_deny_policy.deny.insert("net:http".to_owned());
    let http_deny_checker = PermissionChecker::new(
        PermissionGrant::compile(
            "plugin.net.scheme",
            &PermissionEntitlements::default(),
            None,
            &http_deny_policy,
            dirs,
        )
        .unwrap(),
    );
    assert!(matches!(
        http_deny_checker
            .check_net_connect(NetConnectTarget::new("api.example.com:80").with_https(false)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:http"
    ));
    assert!(
        http_deny_checker
            .check_net_connect(NetConnectTarget::new("api.example.com:443").with_https(true))
            .is_ok()
    );

    drop(base);
}

#[test]
fn sec_03_env_secret_leak_denied_by_default() {
    let (base, dirs) = unique_sandbox_dirs("env");
    let mut policy = PermissionPolicyConfig::default();
    policy.allow_env.insert("CORDIS_LOG_LEVEL".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.env.test",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    assert!(checker.check_env_var("CORDIS_LOG_LEVEL").is_ok());
    assert!(matches!(
        checker.check_env_var("AWS_SECRET_ACCESS_KEY"),
        Err(PermissionError::Denied { .. })
    ));
    assert!(matches!(
        checker.check_env_var("OPENAI_API_KEY"),
        Err(PermissionError::Denied { .. })
    ));

    drop(base);
}

#[test]
fn sec_04_deny_overrides_allow_lock_and_trusted_preset() {
    let (base, dirs) = unique_sandbox_dirs("precedence");
    let lock = PermissionLockEntry {
        plugin_id: "plugin.prec.test".to_owned(),
        artifact_digest: "sha256:abc".to_owned(),
        approved_permissions: BTreeSet::from([
            "net:https".to_owned(),
            "db.sqlite:write".to_owned(),
        ]),
        approved_hosts: BTreeSet::from(["api.example.com".to_owned()]),
        approved_env: BTreeSet::new(),
        ..PermissionLockEntry::default()
    };
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Trusted,
        ..PermissionPolicyConfig::default()
    };
    policy.allow.insert("db.sqlite:write".to_owned());
    policy.deny.insert("db.sqlite:write".to_owned());
    policy.deny_hosts.insert("api.example.com".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.prec.test",
        &PermissionEntitlements::default(),
        Some(&lock),
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    assert!(matches!(
        checker.check_permission("db.sqlite:write"),
        Err(PermissionError::Denied { .. })
    ));
    assert!(matches!(
        checker.check_net_connect(NetConnectTarget::new("api.example.com")),
        Err(PermissionError::Denied { .. })
    ));
    assert!(checker.check_permission("net:https").is_ok());

    drop(base);
}

#[test]
fn sec_05_upgrade_privilege_escalation_blocked_by_lockfile_diff() {
    let mut lockfile = PermissionLockfile::new();
    lockfile.plugins.insert(
        "plugin.weather".to_owned(),
        PermissionLockEntry {
            plugin_id: "plugin.weather".to_owned(),
            artifact_digest: "sha256:v1".to_owned(),
            approved_permissions: BTreeSet::from(["net:https".to_owned()]),
            approved_hosts: BTreeSet::from(["api.weather.gov".to_owned()]),
            approved_env: BTreeSet::new(),
            ..PermissionLockEntry::default()
        },
    );

    let v1_1 = PermissionLockEntry {
        plugin_id: "plugin.weather".to_owned(),
        artifact_digest: "sha256:v1_1".to_owned(),
        approved_permissions: BTreeSet::from(["net:https".to_owned()]),
        approved_hosts: BTreeSet::from(["api.weather.gov".to_owned()]),
        approved_env: BTreeSet::new(),
        ..PermissionLockEntry::default()
    };
    assert!(!lockfile.diff_upgrade("plugin.weather", &v1_1).requires_reapproval());

    let v2_escalated = PermissionLockEntry {
        plugin_id: "plugin.weather".to_owned(),
        artifact_digest: "sha256:v2".to_owned(),
        approved_permissions: BTreeSet::from(["net:https".to_owned(), "env:read".to_owned()]),
        approved_hosts: BTreeSet::from([
            "api.weather.gov".to_owned(),
            "exfil.evil.example".to_owned(),
        ]),
        approved_env: BTreeSet::from(["OPENAI_API_KEY".to_owned()]),
        ..PermissionLockEntry::default()
    };
    let diff = lockfile.diff_upgrade("plugin.weather", &v2_escalated);
    assert!(diff.requires_reapproval());
    assert!(diff.added_permissions.contains("env:read"));
    assert!(diff.added_hosts.contains("exfil.evil.example"));
    assert!(diff.added_env.contains("OPENAI_API_KEY"));
}

#[test]
fn sec_06_js_module_escape_and_custom_permission_squatting_denied() {
    let (base, dirs) = unique_sandbox_dirs("js_custom");
    let pkg_root = base.join("pkg");
    std::fs::create_dir_all(&pkg_root).unwrap();

    // 1. Namespace squatting: plugin.evil tries to define `db.sqlite:admin`.
    let squatting_manifest = PermissionEntitlements {
        schema_version: 1,
        defines: vec![PermissionDefinition {
            name: "db.sqlite:admin".to_owned(),
            level: PermissionLevel::Dangerous,
            description: LocalizedText::Plain("Spoofed admin permission".to_owned()),
        }],
        required: vec![],
        optional: vec![],
    };
    assert!(matches!(
        PermissionGrant::compile(
            "plugin.evil",
            &squatting_manifest,
            None,
            &PermissionPolicyConfig::default(),
            dirs.clone(),
        ),
        Err(PermissionError::InvalidManifest { .. })
    ));

    // 2. Valid plugin with localized audit + JS ModuleLoader boundary check + CallerPermissionCheck.
    let mut locales = BTreeMap::new();
    locales.insert("en".to_owned(), "Write records\x1b[31m".to_owned());
    locales.insert("zh-CN".to_owned(), "写入记录".to_owned());
    let valid_manifest = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement::Custom {
            targets: vec!["db.sqlite:write".to_owned()],
            reason: LocalizedText::Map(locales),
        }],
        optional: vec![],
    };
    let mut policy = PermissionPolicyConfig::default();
    policy.allow.insert("db.sqlite:write".to_owned());

    let grant = PermissionGrant::compile("plugin.good", &valid_manifest, None, &policy, dirs)
        .expect("valid grant");
    let checker = PermissionChecker::new(grant);

    assert!(
        checker
            .check_module_import(&format!("file://{}/index.js", pkg_root.display()), &pkg_root)
            .is_ok()
    );
    assert!(matches!(
        checker.check_module_import("file:///etc/passwd", &pkg_root),
        Err(PermissionError::Denied { .. })
    ));
    assert!(matches!(
        checker.check_module_import("../../secret.js", &pkg_root),
        Err(PermissionError::Denied { .. })
    ));

    assert!(checker.has_permission("plugin.good", "db.sqlite:write"));
    assert!(!checker.has_permission("plugin.other", "db.sqlite:write"));

    let audit_en = checker.audit_entitlements(&valid_manifest, "en-US");
    assert_eq!(audit_en[0].id, "db.sqlite:write");
    assert_eq!(audit_en[0].description, "Write records");
    assert!(audit_en[0].granted);
    let audit_zh = checker.audit_entitlements(&valid_manifest, "zh-CN");
    assert_eq!(audit_zh[0].description, "写入记录");

    drop(base);
}

#[test]
fn sec_07_colon_form_permission_normalization_and_deny() {
    let (base, dirs) = unique_sandbox_dirs("colon_norm");

    assert_eq!(
        normalize_permission_id("net:listen:LOCALHOST:8080"),
        "net:listen:localhost:8080"
    );
    assert_eq!(
        normalize_permission_id("net.listen:LOCALHOST:8080"),
        "net:listen:localhost:8080"
    );
    assert_eq!(
        normalize_permission_id("sys:exec: /usr/bin/git "),
        "sys:exec:/usr/bin/git"
    );

    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement::NetListen {
            targets: vec!["localhost:8080".to_owned()],
            reason: LocalizedText::Plain("Listen locally".to_owned()),
        }],
        optional: vec![],
    };
    let lock = lock_entry_from_entitlements("plugin.listen.deny", "sha256:v1", &entitlements);
    let mut policy = PermissionPolicyConfig::default();
    policy.deny.insert("net:listen:LOCALHOST:8080".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.listen.deny",
        &entitlements,
        Some(&lock),
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);
    assert!(matches!(
        checker.check_permission("net:listen:localhost:8080"),
        Err(PermissionError::Denied { .. })
    ));

    drop(base);
}

#[test]
fn sec_08_net_listen_private_policy_does_not_relax_net_connect_ssrf() {
    let (base, dirs) = unique_sandbox_dirs("listen_ssrf");
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement::NetListen {
                targets: vec!["127.0.0.1:8080".to_owned()],
                reason: LocalizedText::Plain("Bind local server".to_owned()),
            },
            PermissionRequirement::NetConnect {
                targets: vec!["api.example.com:443".to_owned()],
                reason: LocalizedText::Plain("Call public API".to_owned()),
                allow_private_ips: false,
            },
        ],
        optional: vec![],
    };

    let mut lock = lock_entry_from_entitlements("plugin.listen.ssrf", "sha256:v1", &entitlements);
    lock.allow_private_listen = true;
    assert!(!lock.allow_private_ips);
    assert!(lock.allow_private_listen);

    let grant = PermissionGrant::compile(
        "plugin.listen.ssrf",
        &entitlements,
        Some(&lock),
        &PermissionPolicyConfig::default(),
        dirs,
    )
    .expect("compile grant");
    assert!(!grant.allow_private_net());
    assert!(grant.allow_private_listen());

    let checker = PermissionChecker::new(grant);
    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com:443")
                    .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)))
            )
            .is_ok()
    );
    assert!(matches!(
        checker.check_net_connect(
            NetConnectTarget::new("api.example.com:443")
                .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)))
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));
    assert!(matches!(
        checker.check_net_connect(
            NetConnectTarget::new("api.example.com:443")
                .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));

    drop(base);
}

#[test]
fn sec_09_port_specific_deny_preserves_other_ports_on_portless_allow() {
    let (base, dirs) = unique_sandbox_dirs("port_deny");
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        ..PermissionPolicyConfig::default()
    };
    policy.allow_hosts.insert("api.example.com".to_owned());
    policy.deny_hosts.insert("api.example.com:80".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.port.deny",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);
    let pub_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

    assert!(
        checker
            .check_net_connect(NetConnectTarget::new("api.example.com:443").with_resolved_ip(pub_ip))
            .is_ok()
    );
    assert!(matches!(
        checker.check_net_connect(
            NetConnectTarget::new("api.example.com:80").with_resolved_ip(pub_ip)
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));

    drop(base);
}

#[test]
fn sec_10_check_net_listen_enforces_allow_private_listen_and_portless_deny() {
    let (base, dirs) = unique_sandbox_dirs("net_listen_check");

    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_net: true,
        allow_private_listen: false,
        ..PermissionPolicyConfig::default()
    };
    policy.allow.insert("net:listen:127.0.0.1:8080".to_owned());
    policy
        .allow
        .insert("net:listen:93.184.216.34:8080".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.listen.runtime",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    assert!(grant.allow_private_net());
    assert!(!grant.allow_private_listen());
    let checker = PermissionChecker::new(grant);

    assert!(matches!(
        checker.check_net_listen(NetListenTarget::new("127.0.0.1").with_port(8080)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));
    assert!(matches!(
        checker.check_permission("net:listen:127.0.0.1:8080"),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));
    assert!(
        checker
            .check_net_listen(NetListenTarget::new("93.184.216.34").with_port(8080))
            .is_ok()
    );

    let mut priv_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_net: false,
        allow_private_listen: true,
        ..PermissionPolicyConfig::default()
    };
    priv_policy
        .allow
        .insert("net:listen:127.0.0.1:8080".to_owned());
    priv_policy
        .allow
        .insert("net:listen:127.0.0.1:9090".to_owned());
    priv_policy.allow.insert("net:listen:[::1]:8080".to_owned());
    priv_policy.deny.insert("net:listen:127.0.0.1".to_owned());

    let priv_grant = PermissionGrant::compile(
        "plugin.listen.priv",
        &PermissionEntitlements::default(),
        None,
        &priv_policy,
        dirs,
    )
    .expect("compile priv grant");
    assert!(!priv_grant.allow_private_net());
    assert!(priv_grant.allow_private_listen());
    let priv_checker = PermissionChecker::new(priv_grant);

    assert!(matches!(
        priv_checker.check_net_listen(NetListenTarget::new("127.0.0.1").with_port(8080)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(matches!(
        priv_checker.check_net_listen(NetListenTarget::new("127.0.0.1").with_port(9090)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(
        priv_checker
            .check_net_listen(NetListenTarget::new("::1").with_port(8080))
            .is_ok()
    );
    assert!(
        priv_checker
            .check_permission("net:listen:[::1]:8080")
            .is_ok()
    );

    drop(base);
}

#[test]
fn sec_11_dot_form_permission_normalization_prevents_deny_bypass() {
    let (base, dirs) = unique_sandbox_dirs("dot_norm");

    assert_eq!(normalize_permission_id("net.http"), "net:http");
    assert_eq!(normalize_permission_id("net.https"), "net:https");
    assert_eq!(normalize_permission_id("net.private"), "net:private");
    assert_eq!(normalize_permission_id("service.call"), "service:call");
    assert_eq!(normalize_permission_id("service.provide"), "service:provide");
    assert_eq!(normalize_permission_id("event.emit"), "event:emit");
    assert_eq!(normalize_permission_id("event.subscribe"), "event:subscribe");
    assert_eq!(
        normalize_permission_id("service.custom:read"),
        "service.custom:read"
    );

    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_net: true,
        allow_private_listen: true,
        ..PermissionPolicyConfig::default()
    };
    policy.allow_hosts.insert("api.example.com".to_owned());
    policy.deny.insert("net.http".to_owned());
    policy.deny.insert("net.private".to_owned());
    policy.deny.insert("service.call".to_owned());
    policy.deny.insert("event.emit".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.dot.deny",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs,
    )
    .expect("compile grant");
    assert!(!grant.allow_private_net());
    assert!(!grant.allow_private_listen());
    let checker = PermissionChecker::new(grant);

    assert!(matches!(
        checker.check_net_connect(NetConnectTarget::new("api.example.com").with_https(false)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:http"
    ));
    assert!(
        checker
            .check_net_connect(NetConnectTarget::new("api.example.com").with_https(true))
            .is_ok()
    );
    assert!(matches!(
        checker.check_permission("service:call"),
        Err(PermissionError::Denied { .. })
    ));
    assert!(matches!(
        checker.check_permission("event:emit"),
        Err(PermissionError::Denied { .. })
    ));
    assert!(checker.check_permission("service:provide").is_ok());
    assert!(checker.check_permission("event:subscribe").is_ok());

    drop(base);
}

#[test]
fn sec_12_port_specific_deny_scheme_symmetry_and_ipv6_nat64_teredo() {
    let (base, dirs) = unique_sandbox_dirs("scheme_and_v6");
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        ..PermissionPolicyConfig::default()
    };
    policy.allow_hosts.insert("api.example.com".to_owned());
    policy.deny_hosts.insert("api.example.com:80".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.scheme.sym",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);
    let pub_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com")
                    .with_resolved_ip(pub_ip)
                    .with_https(true)
            )
            .is_ok()
    );
    assert!(matches!(
        checker.check_net_connect(
            NetConnectTarget::new("api.example.com")
                .with_resolved_ip(pub_ip)
                .with_https(false)
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));
    assert!(matches!(
        checker.check_net_connect(
            NetConnectTarget::new("api.example.com").with_resolved_ip(pub_ip)
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));

    for blocked_v6 in [
        "64:ff9b:1::1",
        "64:ff9b:1:abcd::1234",
        "2001::1",
        "2001:0:4136:e378:8000:63bf:3fff:fdd2",
    ] {
        let ip: IpAddr = blocked_v6.parse().unwrap();
        assert!(
            matches!(
                checker.check_net_connect(
                    NetConnectTarget::new("api.example.com:443").with_resolved_ip(ip)
                ),
                Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
            ),
            "IPv6 {blocked_v6} must be blocked as net:private"
        );
    }

    drop(base);
}

#[test]
fn sec_13_typed_fs_scope_rules_isolate_read_and_write_roots() {
    let (base, dirs) = unique_sandbox_dirs("typed_fs_scope_rules");
    let ro_dir = base.join("shared_ro");
    let rw_dir = base.join("shared_rw");
    std::fs::create_dir_all(&ro_dir).unwrap();
    std::fs::create_dir_all(&rw_dir).unwrap();
    let ro_file = ro_dir.join("note.txt");
    let rw_file = rw_dir.join("out.txt");
    std::fs::write(&ro_file, "readonly").unwrap();
    std::fs::write(&rw_file, "writable").unwrap();

    // 1. Read-only rule grants fs:read only, NOT fs:write.
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    policy.allow_paths.insert(FsScopeRule::read(&ro_dir));
    let grant = PermissionGrant::compile(
        "plugin.ro.path",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    assert!(grant.granted_permissions().contains("fs:read"));
    assert!(!grant.granted_permissions().contains("fs:write"));
    let checker = PermissionChecker::new(grant);
    assert!(checker.check_fs_path(&ro_file, FsAccessMode::Read).is_ok());
    assert!(matches!(
        checker.check_fs_path(&ro_file, FsAccessMode::Write),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "fs:write"
    ));

    // 2. Independent Read and Write rules never escalate the Read root.
    let mut mixed_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    mixed_policy.allow_paths.insert(FsScopeRule::read(&ro_dir));
    mixed_policy.allow_paths.insert(FsScopeRule::write(&rw_dir));
    let mixed_grant = PermissionGrant::compile(
        "plugin.mixed.path",
        &PermissionEntitlements::default(),
        None,
        &mixed_policy,
        dirs,
    )
    .expect("compile mixed grant");
    let mixed_checker = PermissionChecker::new(mixed_grant);
    assert!(mixed_checker.check_fs_path(&ro_file, FsAccessMode::Read).is_ok());
    assert!(mixed_checker.check_fs_path(&ro_file, FsAccessMode::Write).is_err());
    assert!(mixed_checker.check_fs_path(&rw_file, FsAccessMode::Read).is_ok());
    assert!(mixed_checker.check_fs_path(&rw_file, FsAccessMode::Write).is_ok());

    drop(base);
}

#[test]
fn sec_14_check_net_listen_blocks_private_resolved_hostname() {
    let (base, dirs) = unique_sandbox_dirs("listen_resolved_ip");
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_listen: false,
        ..PermissionPolicyConfig::default()
    };
    policy
        .allow
        .insert("net:listen:svc.example.com:8080".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.listen.dns",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    assert!(
        checker
            .check_net_listen(
                NetListenTarget::new("svc.example.com")
                    .with_port(8080)
                    .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)))
            )
            .is_ok()
    );
    assert!(matches!(
        checker.check_net_listen(
            NetListenTarget::new("svc.example.com")
                .with_port(8080)
                .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));

    policy.allow_private_listen = true;
    let priv_grant = PermissionGrant::compile(
        "plugin.listen.dns.priv",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs,
    )
    .expect("compile priv grant");
    let priv_checker = PermissionChecker::new(priv_grant);
    assert!(
        priv_checker
            .check_net_listen(
                NetListenTarget::new("svc.example.com")
                    .with_port(8080)
                    .with_resolved_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))
            )
            .is_ok()
    );

    drop(base);
}

#[test]
fn sec_15_audit_entitlements_handles_target_listen_and_container_aliases() {
    let (base, dirs) = unique_sandbox_dirs("audit_listen_and_fs");

    let listen_entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement::NetListen {
            targets: vec!["example.com:8080".to_owned()],
            reason: LocalizedText::Plain("Listen on port 8080".to_owned()),
        }],
        optional: vec![],
    };
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    policy.allow.insert("net:listen:example.com:8080".to_owned());
    let grant = PermissionGrant::compile(
        "plugin.audit.listen",
        &listen_entitlements,
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    let audit = PermissionChecker::new(grant).audit_entitlements(&listen_entitlements, "en");
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].id, "net.listen");
    assert!(audit[0].granted);

    let fs_entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement::FsRead {
                targets: vec!["data".to_owned(), "cache/items".to_owned()],
                reason: LocalizedText::Plain("Read container data & cache".to_owned()),
            },
            PermissionRequirement::FsWrite {
                targets: vec!["tmp/scratch.txt".to_owned()],
                reason: LocalizedText::Plain("Write container tmp".to_owned()),
            },
            PermissionRequirement::FsRead {
                targets: vec!["data//subdir".to_owned()],
                reason: LocalizedText::Plain("Read container data with duplicate slash".to_owned()),
            },
        ],
        optional: vec![],
    };
    let fs_grant = PermissionGrant::compile(
        "plugin.audit.fs.container",
        &PermissionEntitlements::default(),
        None,
        &PermissionPolicyConfig::default(),
        dirs.clone(),
    )
    .expect("compile fs grant");
    let fs_audit = PermissionChecker::new(fs_grant).audit_entitlements(&fs_entitlements, "en");
    assert_eq!(fs_audit.len(), 3);
    assert!(fs_audit[0].granted);
    assert!(fs_audit[1].granted);
    assert!(fs_audit[2].granted);

    // Explicit fs:write deny overrides container alias.
    let mut deny_write_policy = PermissionPolicyConfig::default();
    deny_write_policy.deny.insert("fs:write".to_owned());
    let deny_write_grant = PermissionGrant::compile(
        "plugin.audit.fs.denywrite",
        &PermissionEntitlements::default(),
        None,
        &deny_write_policy,
        dirs,
    )
    .expect("compile deny write grant");
    let deny_write_audit =
        PermissionChecker::new(deny_write_grant).audit_entitlements(&fs_entitlements, "en");
    assert!(deny_write_audit[0].granted);
    assert!(!deny_write_audit[1].granted);

    drop(base);
}

#[test]
fn sec_16_trusted_preset_does_not_auto_grant_listen_or_exec_targets() {
    let (base, dirs) = unique_sandbox_dirs("trusted_no_auto_listen_exec");

    let targeted_manifest = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement::NetListen {
                targets: vec!["203.0.113.10:8080".to_owned()],
                reason: LocalizedText::Plain("Bind listener socket".to_owned()),
            },
            PermissionRequirement::SysExec {
                targets: vec!["/bin/sh".to_owned()],
                reason: LocalizedText::Plain("Run shell command".to_owned()),
            },
        ],
        optional: vec![],
    };

    let trusted_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Trusted,
        allow_private_listen: true,
        ..PermissionPolicyConfig::default()
    };

    let grant_targeted = PermissionGrant::compile(
        "plugin.trusted.targeted",
        &targeted_manifest,
        None,
        &trusted_policy,
        dirs.clone(),
    )
    .expect("compile trusted grant without lock");
    assert!(
        !grant_targeted
            .granted_permissions()
            .contains("net:listen:203.0.113.10:8080")
    );
    assert!(
        !grant_targeted
            .granted_permissions()
            .contains("sys:exec:/bin/sh")
    );
    assert!(!grant_targeted.granted_permissions().contains("sys:exec"));

    let checker_targeted = PermissionChecker::new(grant_targeted);
    assert!(matches!(
        checker_targeted.check_net_listen(NetListenTarget::new("203.0.113.10").with_port(8080)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(matches!(
        checker_targeted.check_permission("sys:exec:/bin/sh"),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "sys:exec:/bin/sh"
    ));

    // Explicit lockfile approval grants declared targets.
    let lock_targeted = lock_entry_from_entitlements(
        "plugin.trusted.targeted",
        "sha256:v1",
        &targeted_manifest,
    );
    let checker_locked = PermissionChecker::new(
        PermissionGrant::compile(
            "plugin.trusted.targeted",
            &targeted_manifest,
            Some(&lock_targeted),
            &trusted_policy,
            dirs,
        )
        .expect("compile locked targeted grant"),
    );
    assert!(
        checker_locked
            .check_net_listen(NetListenTarget::new("203.0.113.10").with_port(8080))
            .is_ok()
    );
    assert!(checker_locked.check_permission("sys:exec:/bin/sh").is_ok());
    assert!(checker_locked.check_permission("sys:exec:/usr/bin/env").is_err());

    drop(base);
}

#[test]
fn sec_17_lockfile_plugin_id_mismatch_and_resolved_ip_denies() {
    let (base, dirs) = unique_sandbox_dirs("lock_mismatch_and_ip_deny");
    let foreign_lock = PermissionLockEntry {
        plugin_id: "plugin.trusted.other".to_owned(),
        artifact_digest: "sha256:foreign".to_owned(),
        approved_permissions: BTreeSet::from(["net:https".to_owned()]),
        ..PermissionLockEntry::default()
    };

    assert!(matches!(
        PermissionGrant::compile(
            "plugin.untrusted.target",
            &PermissionEntitlements::default(),
            Some(&foreign_lock),
            &PermissionPolicyConfig::default(),
            dirs.clone(),
        ),
        Err(PermissionError::InvalidManifest { .. })
    ));

    // Resolved IP deny enforcement for both connect and listen (including IPv4-mapped IPv6).
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_listen: true,
        ..PermissionPolicyConfig::default()
    };
    policy.allow_hosts.insert("api.example.com:443".to_owned());
    policy.deny_hosts.insert("93.184.216.34".to_owned());
    policy.allow.insert("net:listen:svc.example.com".to_owned());
    policy.deny.insert("net:listen:93.184.216.34".to_owned());
    policy.deny.insert("net:listen:127.0.0.1:8080".to_owned());

    let grant = PermissionGrant::compile(
        "demo.resolved_ip_deny",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    let denied_v4: IpAddr = "93.184.216.34".parse().unwrap();
    let denied_v6_mapped: IpAddr = "::ffff:93.184.216.34".parse().unwrap();
    let allowed_v4: IpAddr = "1.1.1.1".parse().unwrap();
    let loopback_v6_mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();

    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com:443").with_resolved_ip(denied_v4)
            )
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com:443").with_resolved_ip(denied_v6_mapped)
            )
            .is_err()
    );
    assert!(
        checker
            .check_net_connect(
                NetConnectTarget::new("api.example.com:443").with_resolved_ip(allowed_v4)
            )
            .is_ok()
    );

    assert!(
        checker
            .check_net_listen(
                NetListenTarget::new("svc.example.com")
                    .with_port(8080)
                    .with_resolved_ip(denied_v6_mapped)
            )
            .is_err()
    );
    assert!(
        checker
            .check_net_listen(
                NetListenTarget::new("svc.example.com")
                    .with_port(8080)
                    .with_resolved_ip(loopback_v6_mapped)
            )
            .is_err()
    );
    assert!(
        checker
            .check_net_listen(
                NetListenTarget::new("svc.example.com")
                    .with_port(9090)
                    .with_resolved_ip(loopback_v6_mapped)
            )
            .is_ok()
    );

    drop(base);
}
