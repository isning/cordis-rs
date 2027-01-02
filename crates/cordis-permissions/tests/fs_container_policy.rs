//! Filesystem confinement (`Option<ContainerDirs>`, `CheckedFsPath`, `fs:read => fs:write`
//! dominance), JS module specifier segment-exact `"."`/`".."` & UTF-8 guards,
//! `audit_entitlements` non-CWD resolution, and `0` per-call root canonicalization proof.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use cordis_permissions::{
    ContainerDirKind, ContainerDirs, FsAccessMode, FsScopeRule, LocalizedText,
    PermissionEntitlements, PermissionPreset, PermissionRequirement, PluginAuthority,
    confined_path_equal, count_path_resolutions,
};
use support::PolicyRig;

// === 1. Runner & Rig ===

fn make_temp_containers(temp: &tempfile::TempDir) -> ContainerDirs {
    let data = temp.path().join("data");
    let cache = temp.path().join("cache");
    let tmp = temp.path().join("tmp");
    fs::create_dir_all(&data).expect("create data");
    fs::create_dir_all(&cache).expect("create cache");
    fs::create_dir_all(&tmp).expect("create tmp");
    ContainerDirs::try_new(data, cache, tmp).expect("valid container dirs")
}

#[derive(Clone, Copy)]
enum TargetBase {
    Data(&'static str),
    Cache(&'static str),
    Tmp(&'static str),
    AllowedRead(&'static str),
    AllowedWrite(&'static str),
    Outside(&'static str),
    Relative(&'static str),
}

struct FsAccessCase {
    name: &'static str,
    with_containers: bool,
    grant_extra_read: bool,
    grant_extra_write: bool,
    deny: &'static [&'static str],
    target: TargetBase,
    mode: FsAccessMode,
    expect_ok: bool,
    expect_root: Option<ContainerDirKind>,
}

fn assert_fs_access_table(cases: &[FsAccessCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let dirs = make_temp_containers(&temp);
        let extra_ro = temp.path().join("extra_ro");
        let extra_rw = temp.path().join("extra_rw");
        let outside = temp.path().join("data_sibling_outside");
        fs::create_dir_all(&extra_ro).expect("create extra_ro");
        fs::create_dir_all(&extra_rw).expect("create extra_rw");
        fs::create_dir_all(&outside).expect("create outside");

        let mut rig = PolicyRig::new(PermissionPreset::Standard);
        rig.container_dirs = c.with_containers.then(|| dirs.clone());
        rig.policy.deny = c.deny.iter().copied().map(str::to_owned).collect();
        let mut rules = BTreeSet::new();
        if c.grant_extra_read {
            rules.insert(FsScopeRule::read(&extra_ro));
        }
        if c.grant_extra_write {
            rules.insert(FsScopeRule::write(&extra_rw));
        }
        rig.policy.allow_paths = rules;

        let checker = rig.build_checker();
        let target_path: PathBuf = match c.target {
            TargetBase::Data(rel) => dirs.data_dir.join(rel),
            TargetBase::Cache(rel) => dirs.cache_dir.join(rel),
            TargetBase::Tmp(rel) => dirs.tmp_dir.join(rel),
            TargetBase::AllowedRead(rel) => extra_ro.join(rel),
            TargetBase::AllowedWrite(rel) => extra_rw.join(rel),
            TargetBase::Outside(rel) => outside.join(rel),
            TargetBase::Relative(rel) => PathBuf::from(rel),
        };

        let res = checker.check_fs_path(&target_path, c.mode);
        if res.is_ok() != c.expect_ok {
            failures.push(format!(
                "case [{}]: path={} mode={:?} expected_ok={} got={res:?}",
                c.name,
                target_path.display(),
                c.mode,
                c.expect_ok
            ));
            continue;
        }
        if let (Ok(checked), Some(kind)) = (&res, c.expect_root) {
            let expected_dir =
                fs::canonicalize(dirs.get(kind)).unwrap_or_else(|_| dirs.get(kind).to_path_buf());
            if !confined_path_equal(&checked.matched_root, &expected_dir) {
                failures.push(format!(
                    "case [{}]: matched_root={} != expected container root={}",
                    c.name,
                    checked.matched_root.display(),
                    expected_dir.display()
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "FsAccessCase failures:\n{}",
        failures.join("\n")
    );
}

struct JsModuleCase {
    name: &'static str,
    specifier: &'static str,
    expect_ok: bool,
}

fn assert_js_module_table(cases: &[JsModuleCase]) {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let pkg_root = temp.path().join("pkg");
    fs::create_dir_all(pkg_root.join("sub")).expect("create sub");
    fs::write(pkg_root.join("index.mjs"), "export default 1;\n").expect("write index");
    fs::write(pkg_root.join("foo..bar.mjs"), "export const x = 2;\n").expect("write double-dot");
    fs::write(pkg_root.join("sub/v1..v2.mjs"), "export const y = 3;\n").expect("write sub");
    fs::write(
        temp.path().join("secret.mjs"),
        "export const leak = true;\n",
    )
    .expect("write outside");

    let checker = PolicyRig::new(PermissionPreset::Restricted).build_checker();
    let mut failures = Vec::new();
    for c in cases {
        let spec = if c.specifier == "@FILE_OK@" {
            url::Url::from_file_path(pkg_root.join("foo..bar.mjs"))
                .unwrap()
                .to_string()
        } else if c.specifier == "@FILE_OUTSIDE@" {
            url::Url::from_file_path(temp.path().join("secret.mjs"))
                .unwrap()
                .to_string()
        } else {
            c.specifier.to_owned()
        };
        let res = checker.check_module_import(&spec, &pkg_root);
        if res.is_ok() != c.expect_ok {
            failures.push(format!(
                "case [{}]: spec={spec:?} expected_ok={} got={res:?}",
                c.name, c.expect_ok
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "JsModuleCase failures:\n{}",
        failures.join("\n")
    );
}

// === 2. Positive & Single-Field Perturbation Table ===

const FS_POSITIVE_CASES: &[FsAccessCase] = &[
    FsAccessCase {
        name: "container_data_dir_read_and_write_match_data_root",
        with_containers: true,
        grant_extra_read: false,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::Data("state.db"),
        mode: FsAccessMode::Write,
        expect_ok: true,
        expect_root: Some(ContainerDirKind::Data),
    },
    FsAccessCase {
        name: "container_cache_dir_matches_cache_root",
        with_containers: true,
        grant_extra_read: false,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::Cache("compiled/mod.cwasm"),
        mode: FsAccessMode::Read,
        expect_ok: true,
        expect_root: Some(ContainerDirKind::Cache),
    },
    FsAccessCase {
        name: "container_tmp_dir_matches_tmp_root",
        with_containers: true,
        grant_extra_read: false,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::Tmp("scratch..v2.tmp"),
        mode: FsAccessMode::Write,
        expect_ok: true,
        expect_root: Some(ContainerDirKind::Tmp),
    },
    FsAccessCase {
        name: "none_container_dirs_denies_container_paths_without_sentinel",
        with_containers: false,
        grant_extra_read: false,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::Data("state.db"),
        mode: FsAccessMode::Read,
        expect_ok: false,
        expect_root: None,
    },
    FsAccessCase {
        name: "extra_allow_paths_read_permits_read_but_blocks_write",
        with_containers: false,
        grant_extra_read: true,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::AllowedRead("config.json"),
        mode: FsAccessMode::Read,
        expect_ok: true,
        expect_root: None,
    },
    FsAccessCase {
        name: "extra_allow_paths_read_only_rejects_write_mode",
        with_containers: false,
        grant_extra_read: true,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::AllowedRead("config.json"),
        mode: FsAccessMode::Write,
        expect_ok: false,
        expect_root: None,
    },
    FsAccessCase {
        name: "extra_allow_paths_write_permits_both_write_and_read",
        with_containers: false,
        grant_extra_read: false,
        grant_extra_write: true,
        deny: &[],
        target: TargetBase::AllowedWrite("output.log"),
        mode: FsAccessMode::Write,
        expect_ok: true,
        expect_root: None,
    },
    FsAccessCase {
        name: "fs_read_denial_dominates_fs_write_even_inside_container_and_allow_paths",
        with_containers: true,
        grant_extra_read: false,
        grant_extra_write: true,
        deny: &["fs:read"],
        target: TargetBase::Data("blocked.txt"),
        mode: FsAccessMode::Write,
        expect_ok: false,
        expect_root: None,
    },
    FsAccessCase {
        name: "fs_write_denial_blocks_write_while_preserving_container_read",
        with_containers: true,
        grant_extra_read: false,
        grant_extra_write: false,
        deny: &["fs:write"],
        target: TargetBase::Data("readonly.txt"),
        mode: FsAccessMode::Read,
        expect_ok: true,
        expect_root: Some(ContainerDirKind::Data),
    },
];

const JS_MODULE_POSITIVE_CASES: &[JsModuleCase] = &[
    JsModuleCase {
        name: "dot_slash_relative_entry",
        specifier: "./index.mjs",
        expect_ok: true,
    },
    JsModuleCase {
        name: "bare_single_dot_resolves_to_package_root",
        specifier: ".",
        expect_ok: true,
    },
    JsModuleCase {
        name: "percent_encoded_single_dot_resolves_to_package_root",
        specifier: "%2e",
        expect_ok: true,
    },
    JsModuleCase {
        name: "intra_segment_double_dots_in_bare_filename",
        specifier: "foo..bar.mjs",
        expect_ok: true,
    },
    JsModuleCase {
        name: "intra_segment_double_dots_in_nested_subpath",
        specifier: "sub/v1..v2.mjs?ver=1#top",
        expect_ok: true,
    },
    JsModuleCase {
        name: "parent_hop_remaining_inside_package_root",
        specifier: "./sub/../index.mjs",
        expect_ok: true,
    },
    JsModuleCase {
        name: "file_url_inside_package_root",
        specifier: "@FILE_OK@",
        expect_ok: true,
    },
];

// === 3. Boundary & Fail-Closed Table ===

const FS_BOUNDARY_CASES: &[FsAccessCase] = &[
    FsAccessCase {
        name: "relative_path_rejected_fail_closed",
        with_containers: true,
        grant_extra_read: false,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::Relative("data/state.db"),
        mode: FsAccessMode::Read,
        expect_ok: false,
        expect_root: None,
    },
    FsAccessCase {
        name: "sibling_prefix_collision_data_sibling_outside_rejected",
        with_containers: true,
        grant_extra_read: false,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::Outside("leak.txt"),
        mode: FsAccessMode::Read,
        expect_ok: false,
        expect_root: None,
    },
    FsAccessCase {
        name: "parent_traversal_escaping_container_rejected",
        with_containers: true,
        grant_extra_read: false,
        grant_extra_write: false,
        deny: &[],
        target: TargetBase::Data("../../outside.txt"),
        mode: FsAccessMode::Read,
        expect_ok: false,
        expect_root: None,
    },
];

const JS_MODULE_BOUNDARY_CASES: &[JsModuleCase] = &[
    JsModuleCase {
        name: "empty_specifier_rejected",
        specifier: "",
        expect_ok: false,
    },
    JsModuleCase {
        name: "bare_dot_dot_escapes_package_root",
        specifier: "..",
        expect_ok: false,
    },
    JsModuleCase {
        name: "bare_mid_segment_dot_dot_traversal_rejected",
        specifier: "sub/../../secret.mjs",
        expect_ok: false,
    },
    JsModuleCase {
        name: "percent_encoded_dot_dot_escape_rejected",
        specifier: "%2e%2e/secret.mjs",
        expect_ok: false,
    },
    JsModuleCase {
        name: "percent_encoded_nul_byte_rejected",
        specifier: "./index%00.mjs",
        expect_ok: false,
    },
    JsModuleCase {
        name: "incomplete_percent_encoding_rejected",
        specifier: "./index%2",
        expect_ok: false,
    },
    JsModuleCase {
        name: "remote_https_url_scheme_rejected",
        specifier: "https://evil.example/payload.mjs",
        expect_ok: false,
    },
    JsModuleCase {
        name: "remote_authority_file_url_rejected",
        specifier: "file://evil.example/pkg/index.mjs",
        expect_ok: false,
    },
    JsModuleCase {
        name: "file_url_outside_package_root_rejected",
        specifier: "@FILE_OUTSIDE@",
        expect_ok: false,
    },
    JsModuleCase {
        name: "absolute_unix_path_specifier_rejected",
        specifier: "/etc/passwd",
        expect_ok: false,
    },
    JsModuleCase {
        name: "backslash_separator_rejected",
        specifier: ".\\index.mjs",
        expect_ok: false,
    },
    JsModuleCase {
        name: "bidi_override_character_rejected",
        specifier: "./\u{202E}index.mjs",
        expect_ok: false,
    },
];

#[test]
fn fs_confinement_js_module_and_audit_non_cwd_tables_hold() {
    assert_fs_access_table(FS_POSITIVE_CASES);
    assert_fs_access_table(FS_BOUNDARY_CASES);
    assert_js_module_table(JS_MODULE_POSITIVE_CASES);
    assert_js_module_table(JS_MODULE_BOUNDARY_CASES);

    let temp = tempfile::TempDir::new().expect("tempdir");
    let dirs = make_temp_containers(&temp);

    // Reject relative/empty paths when `Some(invalid_dirs)` is supplied to `PermissionGrant::compile`.
    let mut bad_rig = PolicyRig::new(PermissionPreset::Restricted);
    bad_rig.container_dirs = Some(ContainerDirs {
        data_dir: PathBuf::from("relative/data"),
        cache_dir: dirs.cache_dir.clone(),
        tmp_dir: dirs.tmp_dir.clone(),
    });
    assert!(bad_rig.try_build_grant().is_err());

    // `audit_entitlements`: when `container_dirs` is `None`, relative `"data/db.sqlite"`
    // must report `granted: false` without resolving against process CWD.
    let entitlements = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement::FsRead {
            targets: vec!["data/db.sqlite".to_owned()],
            reason: LocalizedText::Map(BTreeMap::from([
                ("en".to_owned(), "Read SQLite state".to_owned()),
                ("zh-CN".to_owned(), "读取状态库".to_owned()),
            ])),
        }],
        optional: vec![],
    };
    let no_dir_auth =
        PluginAuthority::from_grant(PolicyRig::new(PermissionPreset::Standard).build_grant());
    assert!(no_dir_auth.checker().grant().container_dirs().is_none());
    assert!(no_dir_auth.checker().container_dirs().is_none());
    let items_none = no_dir_auth
        .checker()
        .audit_entitlements(&entitlements, "zh-CN");
    assert_eq!(items_none.len(), 1);
    assert!(!items_none[0].granted);
    assert_eq!(items_none[0].description, "读取状态库");

    let with_dir_auth = no_dir_auth.with_container_dirs(Some(dirs.clone()));
    assert_eq!(
        with_dir_auth.checker().grant().container_dirs(),
        Some(&dirs)
    );
    assert_eq!(with_dir_auth.checker().container_dirs(), Some(&dirs));
    let items_some = with_dir_auth
        .checker()
        .audit_entitlements(&entitlements, "en-US");
    assert!(items_some[0].granted);
    assert_eq!(items_some[0].description, "Read SQLite state");

    // Literal `%25` filename passes `check_module_path` without double-decoding;
    // forbidden characters, traversal, and non-UTF-8 OS paths fail closed across `check_module_path` & `check_module_import`.
    let literal_pct = dirs.data_dir.join("mod_%25_ok.mjs");
    fs::write(&literal_pct, "export default 42;\n").expect("write literal %25");
    let sub_dir = dirs.data_dir.join("sub");
    fs::create_dir_all(&sub_dir).expect("create sub_dir");
    let ok_mod = dirs.data_dir.join("foo..bar.mjs");
    fs::write(&ok_mod, "export const x = 1;\n").expect("write foo..bar.mjs");
    assert!(
        with_dir_auth
            .checker()
            .check_module_path(&literal_pct, &dirs.data_dir)
            .is_ok()
    );
    for bad_mod_path in ["", "a\\b.mjs", "a\nb.mjs", "a\u{202E}b.mjs"] {
        let err = with_dir_auth
            .checker()
            .check_module_path(Path::new(bad_mod_path), &dirs.data_dir)
            .expect_err("check_module_path must reject forbidden characters");
        assert!(
            err.to_string().contains("forbidden characters"),
            "expected forbidden-characters error for {bad_mod_path:?}, got {err}"
        );
    }
    let file_url_base = format!("file://{}", dirs.data_dir.display());
    for ok_spec in [
        "foo..bar.mjs",
        "./sub/../foo..bar.mjs",
        "../data/foo..bar.mjs",
        &format!("{file_url_base}/foo..bar.mjs"),
    ] {
        assert!(
            with_dir_auth
                .checker()
                .check_module_import(ok_spec, &dirs.data_dir)
                .is_ok(),
            "check_module_import must allow {ok_spec:?}"
        );
    }
    for raw_forbidden in [
        "",
        "foo..bar.mjs?q=\\",
        "foo..bar.mjs?q=\n",
        "foo..bar.mjs#frag\u{202E}",
    ] {
        assert!(
            with_dir_auth
                .checker()
                .check_module_import(raw_forbidden, &dirs.data_dir)
                .is_err(),
            "check_module_import must reject raw forbidden chars in {raw_forbidden:?}"
        );
    }
    for bad_spec in [
        "sub/../foo..bar.mjs",
        "../cache/escape.mjs",
        "a%5Cb.mjs",
        "a%0Ab.mjs",
        "a%E2%80%AEb.mjs",
        &format!("{file_url_base}/a%5Cb.mjs"),
        &format!("{file_url_base}/a%0Ab.mjs"),
        &format!("{file_url_base}/a%E2%80%AEb.mjs"),
    ] {
        assert!(
            with_dir_auth
                .checker()
                .check_module_import(bad_spec, &dirs.data_dir)
                .is_err(),
            "check_module_import must reject {bad_spec:?}"
        );
    }

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let outside_secret = temp.path().join("outside_secret.txt");
        fs::write(&outside_secret, "secret").expect("write secret");
        let escape_link = dirs.data_dir.join("escape_link.txt");
        std::os::unix::fs::symlink(&outside_secret, &escape_link).expect("create symlink");
        assert!(
            with_dir_auth
                .checker()
                .check_fs_path(&escape_link, FsAccessMode::Read)
                .is_err()
        );

        let dangling = dirs.data_dir.join("dangling_escape");
        std::os::unix::fs::symlink(temp.path().join("nonexistent_outside"), &dangling)
            .expect("dangling symlink");
        assert!(
            with_dir_auth
                .checker()
                .check_fs_path(&dangling, FsAccessMode::Write)
                .is_err()
        );

        let loop_a = dirs.data_dir.join("loop_a");
        let loop_b = dirs.data_dir.join("loop_b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).expect("loop a");
        std::os::unix::fs::symlink(&loop_a, &loop_b).expect("loop b");
        assert!(
            with_dir_auth
                .checker()
                .check_fs_path(&loop_a, FsAccessMode::Read)
                .is_err()
        );

        let non_utf8 = dirs
            .data_dir
            .join(Path::new(OsStr::from_bytes(b"bad_\xff.mjs")));
        assert!(
            with_dir_auth
                .checker()
                .check_module_path(&non_utf8, &dirs.data_dir)
                .is_err()
        );
    }

    // Full 7-variant `audit_entitlements` report across `Custom`, `FsRead` (`"data"` & `"data/sub"`),
    // `FsWrite`, `NetConnect`, `NetListen`, `EnvRead`, and `SysExec`.
    let full_ent = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement::Custom {
                targets: vec!["db.sqlite:query".to_owned()],
                reason: LocalizedText::Plain("query".to_owned()),
            },
            PermissionRequirement::FsRead {
                targets: vec!["data".to_owned(), "data/cfg.json".to_owned()],
                reason: LocalizedText::Plain("read".to_owned()),
            },
            PermissionRequirement::FsWrite {
                targets: vec!["cache".to_owned()],
                reason: LocalizedText::Plain("write".to_owned()),
            },
            PermissionRequirement::NetConnect {
                targets: vec!["api.example.com:443".to_owned()],
                reason: LocalizedText::Plain("connect".to_owned()),
                allow_private_ips: false,
            },
            PermissionRequirement::NetListen {
                targets: vec!["93.184.216.34:9000".to_owned()],
                reason: LocalizedText::Plain("listen".to_owned()),
            },
            PermissionRequirement::EnvRead {
                targets: vec!["CORDIS_ENV".to_owned()],
                reason: LocalizedText::Plain("env".to_owned()),
            },
            PermissionRequirement::SysExec {
                targets: vec!["ffmpeg".to_owned()],
                reason: LocalizedText::Plain("exec".to_owned()),
            },
        ],
        optional: vec![],
    };
    let full_report = with_dir_auth.checker().audit_entitlements(&full_ent, "en");
    assert_eq!(full_report.len(), 7);
    assert!(
        !full_report[0].granted,
        "unapproved custom perm must report granted=false"
    );
    assert!(
        full_report[1].granted,
        "FsRead on data container should be granted"
    );
    assert!(
        full_report[2].granted,
        "FsWrite on cache container should be granted"
    );
    for (idx, item) in full_report.iter().enumerate().take(7).skip(3) {
        assert!(
            !item.granted,
            "unapproved requirement #{idx} must report granted=false"
        );
    }

    // Granted vs empty-target & private-IP `audit_entitlements` perturbation checks.
    let mut granted_rig = PolicyRig::new(PermissionPreset::Standard);
    granted_rig.container_dirs = Some(dirs.clone());
    granted_rig.policy.allow = BTreeSet::from([
        "db.sqlite:query".to_owned(),
        "net:listen:93.184.216.34:9000".to_owned(),
        "sys:exec:ffmpeg".to_owned(),
    ]);
    granted_rig.policy.allow_hosts = BTreeSet::from(["api.example.com:443".to_owned()]);
    granted_rig.policy.allow_env = BTreeSet::from(["CORDIS_ENV".to_owned()]);
    let granted_checker = granted_rig.build_checker();
    let granted_report = granted_checker.audit_entitlements(&full_ent, "en");
    assert!(granted_report.iter().all(|item| item.granted));

    // `NetConnect { allow_private_ips: true }` must report `granted = false` when `allow_private_net = false`.
    let priv_connect_ent = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![PermissionRequirement::NetConnect {
            targets: vec!["api.example.com:443".to_owned()],
            reason: LocalizedText::Plain("priv".to_owned()),
            allow_private_ips: true,
        }],
        optional: vec![],
    };
    assert!(!granted_checker.audit_entitlements(&priv_connect_ent, "en")[0].granted);

    // Empty `targets` lists across all built-in variants must fail closed (`granted = false`) even when domains are granted.
    let empty_targets_ent = PermissionEntitlements {
        schema_version: 1,
        defines: vec![],
        required: vec![
            PermissionRequirement::FsRead {
                targets: vec![],
                reason: LocalizedText::default(),
            },
            PermissionRequirement::FsWrite {
                targets: vec![],
                reason: LocalizedText::default(),
            },
            PermissionRequirement::NetConnect {
                targets: vec![],
                reason: LocalizedText::default(),
                allow_private_ips: false,
            },
            PermissionRequirement::NetListen {
                targets: vec![],
                reason: LocalizedText::default(),
            },
            PermissionRequirement::EnvRead {
                targets: vec![],
                reason: LocalizedText::default(),
            },
            PermissionRequirement::SysExec {
                targets: vec![],
                reason: LocalizedText::default(),
            },
        ],
        optional: vec![],
    };
    assert!(
        granted_checker
            .audit_entitlements(&empty_targets_ent, "en")
            .iter()
            .all(|item| !item.granted)
    );
}

// === 4. Pre-Normalized Root Zero-Per-Call-Canonicalization Probe ===

#[test]
fn check_fs_path_performs_zero_per_call_root_resolutions() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let dirs = make_temp_containers(&temp);
    let mut allow_paths = BTreeSet::new();
    for idx in 0..4_u32 {
        let p = temp.path().join(format!("allowed_root_{idx}"));
        fs::create_dir_all(&p).expect("create allowed root");
        allow_paths.insert(FsScopeRule::read(p));
    }

    let mut rig = PolicyRig::new(PermissionPreset::Standard);
    rig.container_dirs = Some(dirs.clone());
    rig.policy.allow_paths = allow_paths;

    // Construction pre-resolves the 4 allowed roots (in `PermissionGrant::compile`)
    // and the 3 container roots (in `PermissionChecker::new`).
    let (checker, init_resolutions) = count_path_resolutions(|| rig.build_checker());
    assert_eq!(
        init_resolutions, 7,
        "expected 4 allowed roots + 3 container roots resolved once at construction"
    );

    let target_in_tmp = dirs.tmp_dir.join("hot_check.bin");
    let (res, hot_resolutions) =
        count_path_resolutions(|| checker.check_fs_path(&target_in_tmp, FsAccessMode::Write));
    assert!(
        res.is_ok(),
        "hot check inside tmp container must succeed: {res:?}"
    );
    assert_eq!(
        hot_resolutions, 1,
        "expected exactly 1 resolution (target path only; 0 root resolutions), got {hot_resolutions}"
    );

    #[cfg(unix)]
    {
        fs::write(&target_in_tmp, b"ok").expect("write target_in_tmp");
        let curdir_link = dirs.tmp_dir.join("curdir_rel_link.bin");
        std::os::unix::fs::symlink("./hot_check.bin", &curdir_link).expect("create ./ symlink");
        let resolved = checker
            .check_fs_path(&curdir_link, FsAccessMode::Read)
            .expect("intra-container `./` relative symlink must resolve inside tmp_dir");
        assert_eq!(resolved.resolved.as_path(), target_in_tmp.as_path());
    }
}
