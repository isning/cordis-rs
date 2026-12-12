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
