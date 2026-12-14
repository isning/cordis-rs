//! 6-case security permission-denial suite covering filesystem traversal &
//! symlink escape, SSRF private/metadata IPs, env secret leaks, policy
//! precedence (`deny > allow > lock > preset`), lockfile upgrade privilege
//! escalation blocking, JS ModuleLoader escape, and custom permission
//! namespace squatting.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use cordis_permissions::{
    PermissionChecker, PermissionError, PermissionGrant, PermissionLockEntry, PermissionLockfile,
    PermissionPolicyConfig, PermissionPreset, lock_entry_from_entitlements, normalize_permission_id,
};
use cordis_plugin_abi::v1::{
    LocalizedText, PermissionDefinition, PermissionEntitlements, PermissionLevel,
    PermissionRequirement,
};
use cordis_plugin_sdk::permissions::{CallerPermissionCheck, ContainerDirs};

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
    assert!(checker.check_fs_path(&dirs.data_dir.join("state.db"), true).is_ok());
    assert!(checker.check_fs_path(&dirs.cache_dir.join("idx.bin"), false).is_ok());

    // Direct host read & `..` traversal are denied.
    assert!(matches!(
        checker.check_fs_path(std::path::Path::new("/etc/passwd"), false),
        Err(PermissionError::Denied { .. })
    ));
    let traversal = dirs.data_dir.join("../../../etc/passwd");
    assert!(matches!(
        checker.check_fs_path(&traversal, false),
        Err(PermissionError::Denied { .. })
    ));

    // Symlink placed inside data_dir pointing to /etc/passwd MUST be blocked!
    #[cfg(unix)]
    {
        let evil_link = dirs.data_dir.join("escape_link");
        std::os::unix::fs::symlink("/etc/passwd", &evil_link).unwrap();
        assert!(matches!(
            checker.check_fs_path(&evil_link, false),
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
            .check_net_host(
                "api.example.com",
                Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)))
            )
            .is_ok()
    );

    // Unlisted external host denied.
    assert!(matches!(
        checker.check_net_host(
            "evil.attacker.com",
            Some(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)))
        ),
        Err(PermissionError::Denied { .. })
    ));

    // DNS rebinding / SSRF to AWS/GCP metadata, loopback, RFC1918, IPv6 loopback denied EVEN for allowlisted host!
    for ssrf_ip in [
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        assert!(
            matches!(
                checker.check_net_host("api.example.com", Some(ssrf_ip)),
                Err(PermissionError::Denied { .. })
            ),
            "SSRF IP {ssrf_ip} must be denied"
        );
    }


    // Non-IPv6 `%` truncation and bracketed non-IPv6 hosts MUST be rejected.
    assert!(matches!(
        checker.check_net_host("api.example.com%2f@evil.com", None),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));
    assert!(matches!(
        checker.check_net_host("[api.example.com]:443", None),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));
    // IPv4-mapped IPv6 loopback / metadata MUST be blocked as net:private.
    let v4_mapped_meta: IpAddr = "::ffff:169.254.169.254".parse().unwrap();
    assert!(matches!(
        checker.check_net_host("api.example.com", Some(v4_mapped_meta)),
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
            dirs.clone(),
        )
        .unwrap(),
    );
    assert!(matches!(
        http_deny_checker.check_net_host_with_scheme("api.example.com:80", None, false),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:http"
    ));
    assert!(http_deny_checker
        .check_net_host_with_scheme("api.example.com:443", None, true)
        .is_ok());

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

    // Explicit deny beats Trusted preset + lock + explicit allow!
    assert!(matches!(
        checker.check_permission("db.sqlite:write"),
        Err(PermissionError::Denied { .. })
    ));
    assert!(matches!(
        checker.check_net_host("api.example.com", None),
        Err(PermissionError::Denied { .. })
    ));
    // Non-denied locked permission remains granted.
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

    // Same permissions on v1.1 -> no reapproval needed.
    let v1_1 = PermissionLockEntry {
        plugin_id: "plugin.weather".to_owned(),
        artifact_digest: "sha256:v1_1".to_owned(),
        approved_permissions: BTreeSet::from(["net:https".to_owned()]),
        approved_hosts: BTreeSet::from(["api.weather.gov".to_owned()]),
        approved_env: BTreeSet::new(),
        ..PermissionLockEntry::default()
    };
    assert!(!lockfile.diff_upgrade("plugin.weather", &v1_1).requires_reapproval());

    // Malicious v2 silently adds `env:read` and exfiltration host -> BLOCKED!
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
        required: vec![PermissionRequirement {
            domain: "db.sqlite:write".to_owned(),
            targets: vec![],
            reason: LocalizedText::Map(locales),
            allow_private_ips: false,
        }],
        optional: vec![],
    };
    let mut policy = PermissionPolicyConfig::default();
    policy.allow.insert("db.sqlite:write".to_owned());

    let grant = PermissionGrant::compile("plugin.good", &valid_manifest, None, &policy, dirs)
        .expect("valid grant");
    let checker = PermissionChecker::new(grant);

    // JS ModuleLoader blocks file:///etc/passwd and ../ escape, allows pkg_root/index.js.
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

    // CallerPermissionCheck grants only matching caller_plugin_id.
    assert!(checker.has_permission("plugin.good", "db.sqlite:write"));
    assert!(!checker.has_permission("plugin.other", "db.sqlite:write"));

    // Localized audit strips ANSI escape sequences and resolves BCP 47!
    let audit_en = checker.audit_entitlements(&valid_manifest, "en-US");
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
        required: vec![PermissionRequirement {
            domain: "net.listen".to_owned(),
            targets: vec!["localhost:8080".to_owned()],
            reason: LocalizedText::Plain("Listen locally".to_owned()),
            allow_private_ips: false,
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
fn sec_08_net_listen_private_ips_does_not_relax_net_connect_ssrf() {
    let (base, dirs) = unique_sandbox_dirs("listen_ssrf");
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement {
                domain: "net.listen".to_owned(),
                targets: vec!["127.0.0.1:8080".to_owned()],
                reason: LocalizedText::Plain("Bind local server".to_owned()),
                allow_private_ips: true,
            },
            PermissionRequirement {
                domain: "net.connect".to_owned(),
                targets: vec!["api.example.com:443".to_owned()],
                reason: LocalizedText::Plain("Call public API".to_owned()),
                allow_private_ips: false,
            },
        ],
        optional: vec![],
    };

    let lock = lock_entry_from_entitlements("plugin.listen.ssrf", "sha256:v1", &entitlements);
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
    assert!(!grant.allow_private_net);
    assert!(grant.allow_private_listen);

    let checker = PermissionChecker::new(grant);
    assert!(
        checker
            .check_net_host(
                "api.example.com:443",
                Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
            )
            .is_ok()
    );
    assert!(matches!(
        checker.check_net_host(
            "api.example.com:443",
            Some(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))),
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));
    assert!(matches!(
        checker.check_net_host(
            "api.example.com:443",
            Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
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

    assert!(
        checker
            .check_net_host(
                "api.example.com:443",
                Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
            )
            .is_ok()
    );
    assert!(matches!(
        checker.check_net_host(
            "api.example.com:80",
            Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));

    drop(base);
}

#[test]
fn sec_10_check_net_listen_enforces_allow_private_listen_and_portless_deny() {
    let (base, dirs) = unique_sandbox_dirs("net_listen_check");

    // 1. allow_private_net=true MUST NOT imply allow_private_listen=true.
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_net: true,
        allow_private_listen: false,
        ..PermissionPolicyConfig::default()
    };
    policy.allow.insert("net:listen:127.0.0.1:8080".to_owned());
    policy.allow.insert("net:listen:93.184.216.34:8080".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.listen.runtime",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    assert!(grant.allow_private_net);
    assert!(!grant.allow_private_listen);
    let checker = PermissionChecker::new(grant);

    // Loopback listen denied when allow_private_listen is false (both via check_net_listen and check_permission).
    assert!(matches!(
        checker.check_net_listen("127.0.0.1", Some(8080)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));
    assert!(matches!(
        checker.check_permission("net:listen:127.0.0.1:8080"),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));
    // Public IP listen succeeds.
    assert!(checker.check_net_listen("93.184.216.34", Some(8080)).is_ok());

    // 2. Enabling policy.allow_private_listen allows loopback listen, while portless deny overrides it.
    let mut priv_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_net: false,
        allow_private_listen: true,
        ..PermissionPolicyConfig::default()
    };
    priv_policy.allow.insert("net:listen:127.0.0.1:8080".to_owned());
    priv_policy.allow.insert("net:listen:127.0.0.1:9090".to_owned());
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
    assert!(!priv_grant.allow_private_net);
    assert!(priv_grant.allow_private_listen);
    let priv_checker = PermissionChecker::new(priv_grant);

    // Portless deny on 127.0.0.1 blocks all ports on 127.0.0.1.
    assert!(matches!(
        priv_checker.check_net_listen("127.0.0.1", Some(8080)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(matches!(
        priv_checker.check_net_listen("127.0.0.1", Some(9090)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    // Non-denied loopback target [::1]:8080 succeeds with allow_private_listen=true.
    assert!(priv_checker.check_net_listen("::1", Some(8080)).is_ok());
    assert!(priv_checker.check_permission("net:listen:[::1]:8080").is_ok());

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
    // Custom third-party permissions with plugin_id prefix must remain intact.
    assert_eq!(normalize_permission_id("service.custom:read"), "service.custom:read");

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
    assert!(!grant.allow_private_net);
    assert!(!grant.allow_private_listen);
    let checker = PermissionChecker::new(grant);

    assert!(matches!(
        checker.check_net_host_with_scheme("api.example.com", None, false),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:http"
    ));
    assert!(checker.check_net_host_with_scheme("api.example.com", None, true).is_ok());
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
    let pub_ip = Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)));

    // Scheme-aware portless check uses default port (443 allowed, 80 denied).
    assert!(checker.check_net_host_with_scheme("api.example.com", pub_ip, true).is_ok());
    assert!(matches!(
        checker.check_net_host_with_scheme("api.example.com", pub_ip, false),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));
    // Scheme-agnostic portless check stays fail-closed when a port-specific deny exists.
    assert!(matches!(
        checker.check_net_host("api.example.com", pub_ip),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:https"
    ));

    // RFC 8215 NAT64 (64:ff9b:1::/48) and Teredo (2001::/32) are blocked as private/metadata IPs.
    for blocked_v6 in [
        "64:ff9b:1::1",
        "64:ff9b:1:abcd::1234",
        "2001::1",
        "2001:0:4136:e378:8000:63bf:3fff:fdd2",
    ] {
        let ip: IpAddr = blocked_v6.parse().unwrap();
        assert!(
            matches!(
                checker.check_net_host("api.example.com:443", Some(ip)),
                Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
            ),
            "IPv6 {blocked_v6} must be blocked as net:private"
        );
    }

    drop(base);
}

#[test]
fn sec_13_allow_paths_does_not_escalate_to_fs_write_and_supports_prefixes() {
    let (base, dirs) = unique_sandbox_dirs("allow_paths_no_escalate");
    let ro_dir = base.join("shared_ro");
    let rw_dir = base.join("shared_rw");
    std::fs::create_dir_all(&ro_dir).unwrap();
    std::fs::create_dir_all(&rw_dir).unwrap();
    let ro_file = ro_dir.join("note.txt");
    let rw_file = rw_dir.join("out.txt");
    std::fs::write(&ro_file, "readonly").unwrap();
    std::fs::write(&rw_file, "writable").unwrap();

    // 1. Bare path in Restricted preset grants fs:read only, NOT fs:write.
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    policy.allow_paths.insert(ro_dir.clone());
    let grant = PermissionGrant::compile(
        "plugin.ro.path",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    assert!(grant.granted_permissions.contains("fs:read"));
    assert!(!grant.granted_permissions.contains("fs:write"));
    let checker = PermissionChecker::new(grant);
    assert!(checker.check_fs_path(&ro_file, false).is_ok());
    assert!(matches!(
        checker.check_fs_path(&ro_file, true),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "fs:write"
    ));

    // 2. Explicit fs:read: and fs:write: prefixes in policy.allow_paths work independently.
    let mut prefixed_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    prefixed_policy
        .allow_paths
        .insert(std::path::PathBuf::from(format!(
            "fs:read:{}",
            ro_dir.display()
        )));
    prefixed_policy
        .allow_paths
        .insert(std::path::PathBuf::from(format!(
            "fs:write:{}",
            rw_dir.display()
        )));
    let prefixed_grant = PermissionGrant::compile(
        "plugin.prefixed.path",
        &PermissionEntitlements::default(),
        None,
        &prefixed_policy,
        dirs,
    )
    .expect("compile prefixed grant");
    let prefixed_checker = PermissionChecker::new(prefixed_grant);
    assert!(prefixed_checker.check_fs_path(&ro_file, false).is_ok());
    assert!(prefixed_checker.check_fs_path(&ro_file, true).is_err());
    assert!(prefixed_checker.check_fs_path(&rw_file, false).is_ok());
    assert!(prefixed_checker.check_fs_path(&rw_file, true).is_ok());

    drop(base);
}

#[test]
fn sec_14_check_net_listen_with_ip_blocks_private_resolved_hostname() {
    let (base, dirs) = unique_sandbox_dirs("listen_resolved_ip");
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_listen: false,
        ..PermissionPolicyConfig::default()
    };
    policy.allow.insert("net:listen:svc.example.com:8080".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.listen.dns",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    // Public resolved IP is allowed.
    assert!(
        checker
            .check_net_listen_with_ip(
                "svc.example.com",
                Some(8080),
                Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
            )
            .is_ok()
    );
    // Private/loopback resolved IP is denied when allow_private_listen is false.
    assert!(matches!(
        checker.check_net_listen_with_ip(
            "svc.example.com",
            Some(8080),
            Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
        ),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:private"
    ));

    // When allow_private_listen is true, private resolved IP is allowed.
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
            .check_net_listen_with_ip(
                "svc.example.com",
                Some(8080),
                Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
            )
            .is_ok()
    );

    drop(base);
}

#[test]
fn sec_15_bare_lockfile_read_paths_do_not_escalate_when_policy_adds_scoped_fs_write() {
    let (base, dirs) = unique_sandbox_dirs("lock_bare_ro_no_escalate");
    let ro_dir = base.join("lock_ro");
    let rw_dir = base.join("policy_rw");
    std::fs::create_dir_all(&ro_dir).unwrap();
    std::fs::create_dir_all(&rw_dir).unwrap();
    let ro_file = ro_dir.join("data.txt");
    let rw_file = rw_dir.join("out.txt");
    std::fs::write(&ro_file, "readonly").unwrap();
    std::fs::write(&rw_file, "writable").unwrap();

    // Lockfile grants only fs:read with a bare approved_paths entry (no fs:write).
    let lock = PermissionLockEntry {
        plugin_id: "plugin.lock.ro".to_owned(),
        artifact_digest: "sha256:v1".to_owned(),
        approved_permissions: BTreeSet::from(["fs:read".to_owned()]),
        approved_paths: BTreeSet::from([ro_dir.to_string_lossy().into_owned()]),
        ..PermissionLockEntry::default()
    };
    // Policy adds a scoped fs:write:<rw_dir> path. This must NOT retroactively escalate ro_dir to writable.
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    policy.allow_paths.insert(PathBuf::from(format!(
        "fs:write:{}",
        rw_dir.display()
    )));

    let grant = PermissionGrant::compile(
        "plugin.lock.ro",
        &PermissionEntitlements::default(),
        Some(&lock),
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    assert!(checker.check_fs_path(&ro_file, false).is_ok());
    assert!(matches!(
        checker.check_fs_path(&ro_file, true),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "fs:write"
    ));
    assert!(checker.check_fs_path(&rw_file, false).is_ok());
    assert!(checker.check_fs_path(&rw_file, true).is_ok());

    // Conversely, when the lockfile itself approves fs:write, bare lock.approved_paths remain writable.
    let mut rw_lock = lock;
    rw_lock.plugin_id = "plugin.lock.rw".to_owned();
    rw_lock.approved_permissions.insert("fs:write".to_owned());
    let rw_grant = PermissionGrant::compile(
        "plugin.lock.rw",
        &PermissionEntitlements::default(),
        Some(&rw_lock),
        &PermissionPolicyConfig {
            preset: PermissionPreset::Restricted,
            ..PermissionPolicyConfig::default()
        },
        dirs,
    )
    .expect("compile rw grant");
    let rw_checker = PermissionChecker::new(rw_grant);
    assert!(rw_checker.check_fs_path(&ro_file, true).is_ok());

    drop(base);
}

#[test]
fn sec_16_audit_entitlements_recognizes_target_specific_net_listen_policy_allow() {
    let (base, dirs) = unique_sandbox_dirs("audit_net_listen");
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement {
            domain: "net.listen".to_owned(),
            targets: vec!["example.com:8080".to_owned()],
            reason: LocalizedText::Plain("Listen on port 8080".to_owned()),
            allow_private_ips: false,
        }],
        optional: vec![],
    };

    // Only the target-specific permission is granted (not bare `net:listen`).
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    policy.allow.insert("net:listen:example.com:8080".to_owned());

    let grant = PermissionGrant::compile(
        "plugin.audit.listen",
        &entitlements,
        None,
        &policy,
        dirs.clone(),
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);
    let audit = checker.audit_entitlements(&entitlements, "en");
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].id, "net.listen");
    assert!(audit[0].granted, "target-specific net:listen policy.allow must audit as granted");

    // If allow_private_ips is required without allow_private_listen, audit must report granted: false.
    let priv_entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement {
            domain: "net.listen".to_owned(),
            targets: vec!["example.com:8080".to_owned()],
            reason: LocalizedText::Plain("Listen privately".to_owned()),
            allow_private_ips: true,
        }],
        optional: vec![],
    };
    let priv_audit = checker.audit_entitlements(&priv_entitlements, "en");
    assert_eq!(priv_audit.len(), 1);
    assert!(!priv_audit[0].granted);

    drop(base);
}

#[test]
fn sec_17_trusted_preset_manifest_fs_write_does_not_escalate_bare_ro_lockfile_paths() {
    let (base, dirs) = unique_sandbox_dirs("trusted_lock_ro_no_escalate");
    let ro_dir = base.join("lock_ro");
    std::fs::create_dir_all(&ro_dir).unwrap();
    let ro_file = ro_dir.join("note.txt");
    std::fs::write(&ro_file, "readonly").unwrap();

    // Manifest requests fs.write, and Trusted preset grants it in step 1.
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement {
            domain: "fs.write".to_owned(),
            targets: vec!["data".to_owned()],
            reason: LocalizedText::Plain("Write plugin data".to_owned()),
            allow_private_ips: false,
        }],
        optional: vec![],
    };

    // Lockfile only approves fs:read and lists a bare approved_paths entry (no fs:write).
    let lock = PermissionLockEntry {
        plugin_id: "plugin.trusted.lock.ro".to_owned(),
        artifact_digest: "sha256:v1".to_owned(),
        approved_permissions: BTreeSet::from(["fs:read".to_owned()]),
        approved_paths: BTreeSet::from([ro_dir.to_string_lossy().into_owned()]),
        ..PermissionLockEntry::default()
    };

    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Trusted,
        ..PermissionPolicyConfig::default()
    };

    let grant = PermissionGrant::compile(
        "plugin.trusted.lock.ro",
        &entitlements,
        Some(&lock),
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    assert!(checker.check_fs_path(&ro_file, false).is_ok());
    assert!(matches!(
        checker.check_fs_path(&ro_file, true),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "fs:write"
    ));

    drop(base);
}

#[test]
fn sec_18_bare_policy_allow_paths_do_not_inherit_write_from_trusted_or_lockfile() {
    let (base, dirs) = unique_sandbox_dirs("policy_bare_path_no_inherit_write");
    let policy_ro_dir = base.join("policy_ro");
    let lock_rw_dir = base.join("lock_rw");
    std::fs::create_dir_all(&policy_ro_dir).unwrap();
    std::fs::create_dir_all(&lock_rw_dir).unwrap();
    let policy_ro_file = policy_ro_dir.join("read_only.txt");
    let lock_rw_file = lock_rw_dir.join("writable.txt");
    std::fs::write(&policy_ro_file, "ro").unwrap();
    std::fs::write(&lock_rw_file, "rw").unwrap();

    // Case 1: Trusted preset + manifest fs.write must NOT make bare policy.allow_paths writable.
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement {
            domain: "fs.write".to_owned(),
            targets: vec!["data".to_owned()],
            reason: LocalizedText::Plain("Write plugin data".to_owned()),
            allow_private_ips: false,
        }],
        optional: vec![],
    };
    let mut trusted_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Trusted,
        ..PermissionPolicyConfig::default()
    };
    trusted_policy.allow_paths.insert(policy_ro_dir.clone());
    let trusted_grant = PermissionGrant::compile(
        "plugin.trusted.bare.policy",
        &entitlements,
        None,
        &trusted_policy,
        dirs.clone(),
    )
    .expect("compile trusted grant");
    let trusted_checker = PermissionChecker::new(trusted_grant);
    assert!(trusted_checker.check_fs_path(&policy_ro_file, false).is_ok());
    assert!(matches!(
        trusted_checker.check_fs_path(&policy_ro_file, true),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "fs:write"
    ));

    // Case 2: Scoped lockfile fs:write must NOT make bare policy.allow_paths writable.
    let lock = PermissionLockEntry {
        plugin_id: "plugin.lock.bare.policy".to_owned(),
        artifact_digest: "sha256:v1".to_owned(),
        approved_permissions: BTreeSet::from(["fs:write".to_owned()]),
        approved_paths: BTreeSet::from([format!("fs:write:{}", lock_rw_dir.display())]),
        ..PermissionLockEntry::default()
    };
    let mut restricted_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    restricted_policy.allow_paths.insert(policy_ro_dir.clone());
    let lock_grant = PermissionGrant::compile(
        "plugin.lock.bare.policy",
        &PermissionEntitlements::default(),
        Some(&lock),
        &restricted_policy,
        dirs.clone(),
    )
    .expect("compile lock grant");
    let lock_checker = PermissionChecker::new(lock_grant);
    assert!(lock_checker.check_fs_path(&lock_rw_file, true).is_ok());
    assert!(lock_checker.check_fs_path(&policy_ro_file, false).is_ok());
    assert!(matches!(
        lock_checker.check_fs_path(&policy_ro_file, true),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "fs:write"
    ));

    // Case 3: Explicit policy.allow containing fs.write DOES make bare policy.allow_paths writable.
    let mut explicit_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
    explicit_policy.allow.insert("fs.write".to_owned());
    explicit_policy.allow_paths.insert(policy_ro_dir.clone());
    let explicit_grant = PermissionGrant::compile(
        "plugin.explicit.bare.policy",
        &PermissionEntitlements::default(),
        None,
        &explicit_policy,
        dirs,
    )
    .expect("compile explicit grant");
    let explicit_checker = PermissionChecker::new(explicit_grant);
    assert!(explicit_checker.check_fs_path(&policy_ro_file, true).is_ok());

    drop(base);
}

#[test]
fn sec_19_audit_entitlements_enforces_empty_target_private_ips_and_container_relative_fs() {
    let (base, dirs) = unique_sandbox_dirs("audit_empty_net_and_container_fs");

    // 1. Empty-target net.connect and net.listen with allow_private_ips: true
    let net_entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement {
                domain: "net.connect".to_owned(),
                targets: vec![],
                reason: LocalizedText::Plain("Connect to private network".to_owned()),
                allow_private_ips: true,
            },
            PermissionRequirement {
                domain: "net.listen".to_owned(),
                targets: vec![],
                reason: LocalizedText::Plain("Listen on private network".to_owned()),
                allow_private_ips: true,
            },
        ],
        optional: vec![],
    };

    let mut policy_no_priv = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        allow_private_net: false,
        allow_private_listen: false,
        ..PermissionPolicyConfig::default()
    };
    policy_no_priv.allow.insert("net:connect".to_owned());
    policy_no_priv.allow.insert("net:listen".to_owned());
    let grant_no_priv = PermissionGrant::compile(
        "plugin.audit.net.nopriv",
        &PermissionEntitlements::default(),
        None,
        &policy_no_priv,
        dirs.clone(),
    )
    .expect("compile no-priv grant");
    let audit_no_priv = PermissionChecker::new(grant_no_priv).audit_entitlements(&net_entitlements, "en");
    assert_eq!(audit_no_priv.len(), 2);
    assert!(!audit_no_priv[0].granted, "empty-target net.connect with allow_private_ips must be false when allow_private_net is false");
    assert!(!audit_no_priv[1].granted, "empty-target net.listen with allow_private_ips must be false when allow_private_listen is false");

    let mut policy_with_priv = policy_no_priv;
    policy_with_priv.allow_private_net = true;
    policy_with_priv.allow_private_listen = true;
    let grant_with_priv = PermissionGrant::compile(
        "plugin.audit.net.priv",
        &PermissionEntitlements::default(),
        None,
        &policy_with_priv,
        dirs.clone(),
    )
    .expect("compile priv grant");
    let audit_with_priv = PermissionChecker::new(grant_with_priv).audit_entitlements(&net_entitlements, "en");
    assert!(audit_with_priv[0].granted);
    assert!(audit_with_priv[1].granted);

    // 2. Container-relative fs.read / fs.write targets ("data", "cache/...", "tmp/...")
    let fs_entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement {
                domain: "fs.read".to_owned(),
                targets: vec!["data".to_owned(), "cache/items".to_owned()],
                reason: LocalizedText::Plain("Read container data & cache".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement {
                domain: "fs.write".to_owned(),
                targets: vec!["tmp/scratch.txt".to_owned()],
                reason: LocalizedText::Plain("Write container tmp".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement {
                domain: "fs.read".to_owned(),
                targets: vec!["data/../escape.txt".to_owned()],
                reason: LocalizedText::Plain("Attempt container escape".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement {
                domain: "fs.read".to_owned(),
                targets: vec!["data//subdir".to_owned()],
                reason: LocalizedText::Plain("Read container data with duplicate slash".to_owned()),
                allow_private_ips: false,
            },
        ],
        optional: vec![],
    };

    let fs_grant = PermissionGrant::compile(
        "plugin.audit.fs.container",
        &PermissionEntitlements::default(),
        None,
        &PermissionPolicyConfig {
            preset: PermissionPreset::Restricted,
            ..PermissionPolicyConfig::default()
        },
        dirs.clone(),
    )
    .expect("compile fs grant");
    let fs_audit = PermissionChecker::new(fs_grant).audit_entitlements(&fs_entitlements, "en");
    assert_eq!(fs_audit.len(), 4);
    assert!(fs_audit[0].granted, "container aliases data and cache/items must audit as granted");
    assert!(fs_audit[1].granted, "container alias tmp/scratch.txt must audit as granted");
    assert!(!fs_audit[2].granted, "traversal out of data/ must audit as denied");
    assert!(
        fs_audit[3].granted,
        "duplicate slash container alias data//subdir must resolve inside data container and audit as granted"
    );

    // Explicit deny of fs:write must cause container alias fs.write to audit as false.
    let mut deny_write_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Restricted,
        ..PermissionPolicyConfig::default()
    };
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
    assert!(!deny_write_audit[1].granted, "explicit fs:write deny must override container alias");

    drop(base);
}

#[test]
fn sec_20_trusted_preset_does_not_auto_grant_listen_or_exec_targets() {
    let (base, dirs) = unique_sandbox_dirs("trusted_no_auto_listen_exec");

    let targeted_manifest = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement {
                domain: "net.listen".to_owned(),
                targets: vec!["203.0.113.10:8080".to_owned()],
                reason: LocalizedText::Plain("Bind listener socket".to_owned()),
                allow_private_ips: true,
            },
            PermissionRequirement {
                domain: "sys.exec".to_owned(),
                targets: vec!["/bin/sh".to_owned()],
                reason: LocalizedText::Plain("Run shell command".to_owned()),
                allow_private_ips: false,
            },
        ],
        optional: vec![],
    };

    let unscoped_exec_manifest = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement {
            domain: "sys.exec".to_owned(),
            targets: vec![],
            reason: LocalizedText::Plain("Run arbitrary executables".to_owned()),
            allow_private_ips: false,
        }],
        optional: vec![],
    };

    // Enable allow_private_listen so net:listen denials prove the target is not auto-granted
    // (rather than failing on TEST-NET-3 IP classification).
    let trusted_policy = PermissionPolicyConfig {
        preset: PermissionPreset::Trusted,
        allow_private_listen: true,
        ..PermissionPolicyConfig::default()
    };

    // 1. Trusted preset with lock_entry: None MUST deny manifest net.listen targets and sys.exec targets.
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
            .granted_permissions
            .contains("net:listen:203.0.113.10:8080")
    );
    assert!(
        !grant_targeted
            .granted_permissions
            .contains("sys:exec:/bin/sh")
    );
    assert!(!grant_targeted.granted_permissions.contains("sys:exec"));

    let checker_targeted = PermissionChecker::new(grant_targeted);
    assert!(matches!(
        checker_targeted.check_net_listen("203.0.113.10", Some(8080)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(matches!(
        checker_targeted.check_permission("net:listen:203.0.113.10:8080"),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(matches!(
        checker_targeted.check_permission("sys:exec:/bin/sh"),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "sys:exec:/bin/sh"
    ));
    assert!(matches!(
        checker_targeted.check_permission("sys:exec"),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "sys:exec"
    ));
    let audit_targeted = checker_targeted.audit_entitlements(&targeted_manifest, "en");
    assert_eq!(audit_targeted.len(), 2);
    assert!(!audit_targeted[0].granted);
    assert!(!audit_targeted[1].granted);

    // 2. Trusted preset with lock_entry: None MUST also reject unscoped sys.exec (targets: []).
    assert!(matches!(
        PermissionGrant::compile(
            "plugin.trusted.unscoped",
            &unscoped_exec_manifest,
            None,
            &trusted_policy,
            dirs.clone(),
        ),
        Err(PermissionError::InvalidManifest { .. })
    ));

    // 3. Explicit lockfile approval grants the declared targets.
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
            dirs.clone(),
        )
        .expect("compile locked targeted grant"),
    );
    assert!(checker_locked.check_net_listen("203.0.113.10", Some(8080)).is_ok());
    assert!(checker_locked.check_permission("sys:exec:/bin/sh").is_ok());
    assert!(checker_locked.check_permission("sys:exec:/usr/bin/env").is_err());

    let lock_unscoped = lock_entry_from_entitlements(
        "plugin.trusted.unscoped",
        "sha256:v1",
        &unscoped_exec_manifest,
    );
    let checker_locked_unscoped = PermissionChecker::new(
        PermissionGrant::compile(
            "plugin.trusted.unscoped",
            &PermissionEntitlements::default(),
            Some(&lock_unscoped),
            &trusted_policy,
            dirs.clone(),
        )
        .expect("compile locked unscoped exec grant"),
    );
    assert!(checker_locked_unscoped.check_permission("sys:exec").is_ok());
    assert!(checker_locked_unscoped.check_permission("sys:exec:/bin/sh").is_ok());

    // 4. Explicit policy.allow approval also grants the declared targets without a lockfile.
    let mut allow_policy = trusted_policy;
    allow_policy
        .allow
        .insert("net:listen:203.0.113.10:8080".to_owned());
    allow_policy.allow.insert("sys:exec:/bin/sh".to_owned());
    let checker_allowed = PermissionChecker::new(
        PermissionGrant::compile(
            "plugin.trusted.allowed",
            &targeted_manifest,
            None,
            &allow_policy,
            dirs,
        )
        .expect("compile policy.allow grant"),
    );
    assert!(checker_allowed.check_net_listen("203.0.113.10", Some(8080)).is_ok());
    assert!(checker_allowed.check_permission("sys:exec:/bin/sh").is_ok());

    drop(base);
}

#[test]
fn sec_21_lockfile_plugin_id_mismatch_rejected() {
    let (base, dirs) = unique_sandbox_dirs("lock_plugin_id_mismatch");
    let foreign_lock = PermissionLockEntry {
        plugin_id: "plugin.trusted.other".to_owned(),
        artifact_digest: "sha256:foreign".to_owned(),
        approved_permissions: BTreeSet::from(["net:https".to_owned(), "env:read".to_owned()]),
        approved_hosts: BTreeSet::from(["api.example.com".to_owned()]),
        approved_env: BTreeSet::from(["SECRET_TOKEN".to_owned()]),
        ..PermissionLockEntry::default()
    };

    // Passing another plugin's lockfile entry MUST be rejected.
    let err = PermissionGrant::compile(
        "plugin.untrusted.target",
        &PermissionEntitlements::default(),
        Some(&foreign_lock),
        &PermissionPolicyConfig::default(),
        dirs.clone(),
    )
    .expect_err("mismatched lockfile plugin_id must be rejected");
    assert!(
        matches!(
            err,
            PermissionError::InvalidManifest {
                ref plugin_id,
                ref reason,
            } if plugin_id == "plugin.untrusted.target" && reason.contains("does not match")
        ),
        "unexpected error for lockfile plugin_id mismatch: {err}"
    );

    // Matching plugin_id succeeds.
    let matching_grant = PermissionGrant::compile(
        "plugin.trusted.other",
        &PermissionEntitlements::default(),
        Some(&foreign_lock),
        &PermissionPolicyConfig::default(),
        dirs.clone(),
    )
    .expect("matching lockfile plugin_id should compile");
    assert!(matching_grant.granted_permissions.contains("net:https"));

    // Empty lockfile plugin_id remains accepted for backwards compatibility.
    let empty_id_lock = PermissionLockEntry {
        plugin_id: String::new(),
        approved_permissions: BTreeSet::from(["net:https".to_owned()]),
        ..PermissionLockEntry::default()
    };
    let empty_id_grant = PermissionGrant::compile(
        "plugin.untrusted.target",
        &PermissionEntitlements::default(),
        Some(&empty_id_lock),
        &PermissionPolicyConfig::default(),
        dirs,
    )
    .expect("empty lockfile plugin_id should compile");
    assert!(empty_id_grant.granted_permissions.contains("net:https"));

    drop(base);
}

#[test]
fn check_net_host_enforces_denied_hosts_ip_rules_on_resolved_ips() {
    let root = std::env::temp_dir().join("cordis_denied_resolved_ip");
    let dirs = ContainerDirs {
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        tmp_dir: root.join("tmp"),
    };
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![],
        optional: vec![],
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow: ["net:connect".to_owned()].into_iter().collect(),
        allow_hosts: ["api.example.com:443".to_owned()].into_iter().collect(),
        deny_hosts: ["93.184.216.34".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let grant = PermissionGrant::compile("demo.denied_resolved_ip", &entitlements, None, &policy, dirs)
        .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    let denied_v4: std::net::IpAddr = "93.184.216.34".parse().unwrap();
    let denied_v6_mapped: std::net::IpAddr = "::ffff:93.184.216.34".parse().unwrap();
    let allowed_v4: std::net::IpAddr = "1.1.1.1".parse().unwrap();

    assert!(checker.check_net_host("api.example.com:443", Some(denied_v4)).is_err());
    assert!(checker.check_net_host("api.example.com:443", Some(denied_v6_mapped)).is_err());
    assert!(checker.check_net_host("api.example.com:443", Some(allowed_v4)).is_ok());
}

#[test]
fn check_net_listen_with_ip_enforces_denied_listen_ip_rules_on_resolved_ips() {
    let (base, dirs) = unique_sandbox_dirs("listen_denied_resolved_ip");
    let mut policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        allow_private_listen: true,
        ..PermissionPolicyConfig::default()
    };
    policy.allow.insert("net:listen:svc.example.com".to_owned());
    policy.deny.insert("net:listen:93.184.216.34".to_owned());
    policy.deny.insert("net:listen:127.0.0.1:8080".to_owned());

    let grant = PermissionGrant::compile(
        "demo.listen_denied_resolved_ip",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = PermissionChecker::new(grant);

    let denied_pub_v4: IpAddr = "93.184.216.34".parse().unwrap();
    let denied_pub_v6_mapped: IpAddr = "::ffff:93.184.216.34".parse().unwrap();
    let allowed_pub_v4: IpAddr = "1.1.1.1".parse().unwrap();
    let loopback_v4: IpAddr = "127.0.0.1".parse().unwrap();
    let loopback_v6_mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();

    // Portless IP deny blocks any port (including IPv4-mapped IPv6).
    assert!(matches!(
        checker.check_net_listen_with_ip("svc.example.com", Some(8080), Some(denied_pub_v4)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(matches!(
        checker.check_net_listen_with_ip("svc.example.com", Some(8080), Some(denied_pub_v6_mapped)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(
        checker
            .check_net_listen_with_ip("svc.example.com", Some(8080), Some(allowed_pub_v4))
            .is_ok()
    );

    // Port-specific IP deny blocks the denied port (and portless checks) while allowing other ports.
    assert!(matches!(
        checker.check_net_listen_with_ip("svc.example.com", Some(8080), Some(loopback_v4)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(matches!(
        checker.check_net_listen_with_ip("svc.example.com", Some(8080), Some(loopback_v6_mapped)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(matches!(
        checker.check_net_listen_with_ip("svc.example.com", None, Some(loopback_v4)),
        Err(PermissionError::Denied { ref permission, .. }) if permission == "net:listen"
    ));
    assert!(
        checker
            .check_net_listen_with_ip("svc.example.com", Some(9090), Some(loopback_v4))
            .is_ok()
    );

    drop(base);
}
