//! Four-section table-driven validator suite for `cordis-permissions-contract`
//! (`plugin_id` `[L0-VERUS]` spec anchor, SemVer, entitlements, and permission identifiers).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::Path;
use std::str::FromStr as _;

use cordis_permissions_contract::{
    ContainerDirKind, FsPathTarget, LocalizedText, MAX_IDENTIFIER_BYTES, MAX_LOCALIZED_TEXT_CHARS,
    PERMISSIONS_SCHEMA_VERSION, PermissionDefinition, PermissionEntitlements, PermissionId,
    PermissionLevel, PermissionRequirement, canonicalize_builtin_permission_domain,
    sanitize_localized_display, split_permission_id, validate_custom_permission_id,
    validate_declared_permission_id, validate_identifier_256, validate_plugin_id,
    validate_plugin_id_bytes, validate_relative_locales_path, validate_semver_version,
};

// === 1. Runner & Rig ===

struct CountingAlloc;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Forwards every allocation directly to `std::alloc::System` while counting
// heap allocations strictly on the thread that armed `COUNTING_ACTIVE`.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = COUNTING_ACTIVE.try_with(|active| {
            if active.get() {
                let _ = THREAD_ALLOCS.try_with(|count| count.set(count.get() + 1));
            }
        });
        // SAFETY: Delegated verbatim to `System::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Delegated verbatim to `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

fn measure_allocations<R>(f: impl FnOnce() -> R) -> (usize, R) {
    COUNTING_ACTIVE.with(|active| active.set(false));
    THREAD_ALLOCS.with(|count| count.set(0));
    COUNTING_ACTIVE.with(|active| active.set(true));
    let out = f();
    COUNTING_ACTIVE.with(|active| active.set(false));
    let allocs = THREAD_ALLOCS.with(Cell::get);
    (allocs, out)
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
}

fn assert_no_table_failures(suite_name: &str, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{suite_name} failed ({} row(s)):\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

#[derive(Clone, Copy, Debug)]
struct PluginIdSpecAnchorCase {
    name: &'static str,
    input: &'static str,
    expected_valid: bool,
}

#[derive(Clone, Copy, Debug)]
struct IdentifierAndPathCase {
    name: &'static str,
    input: &'static str,
    expected_ok: bool,
}

#[derive(Clone, Copy, Debug)]
struct FsTargetCase {
    name: &'static str,
    raw: &'static str,
    expected_container: Option<(ContainerDirKind, Option<&'static str>)>,
    expected_ok: bool,
}

#[derive(Clone, Copy, Debug)]
struct EntitlementsFieldCase {
    name: &'static str,
    owner_plugin_id: &'static str,
    schema_version: u32,
    defined_permission: Option<&'static str>,
    fs_target: Option<&'static str>,
    net_target: Option<&'static str>,
    expected_ok: bool,
}

// === 2. Positive & Single-Field Perturbation Table ===

const PLUGIN_ID_SPEC_ANCHOR_CASES: &[PluginIdSpecAnchorCase] = &[
    PluginIdSpecAnchorCase {
        name: "canonical_reverse_dns",
        input: "org.cordis.weather",
        expected_valid: true,
    },
    PluginIdSpecAnchorCase {
        name: "single_alpha_min_len",
        input: "a",
        expected_valid: true,
    },
    PluginIdSpecAnchorCase {
        name: "single_digit_min_len",
        input: "7",
        expected_valid: true,
    },
    PluginIdSpecAnchorCase {
        name: "mixed_separators_trailing_underscore",
        input: "plugin_v2-core.node_1_",
        expected_valid: true,
    },
    PluginIdSpecAnchorCase {
        name: "exact_64_bytes_boundary",
        input: "a123456789012345678901234567890123456789012345678901234567890123",
        expected_valid: true,
    },
    PluginIdSpecAnchorCase {
        name: "empty_rejected",
        input: "",
        expected_valid: false,
    },
    PluginIdSpecAnchorCase {
        name: "overflow_65_bytes_rejected",
        input: "a1234567890123456789012345678901234567890123456789012345678901234",
        expected_valid: false,
    },
    PluginIdSpecAnchorCase {
        name: "leading_dot_rejected",
        input: ".org.cordis",
        expected_valid: false,
    },
    PluginIdSpecAnchorCase {
        name: "leading_hyphen_rejected",
        input: "-org.cordis",
        expected_valid: false,
    },
    PluginIdSpecAnchorCase {
        name: "leading_underscore_rejected",
        input: "_org.cordis",
        expected_valid: false,
    },
    PluginIdSpecAnchorCase {
        name: "trailing_dot_rejected",
        input: "org.cordis.",
        expected_valid: false,
    },
    PluginIdSpecAnchorCase {
        name: "trailing_hyphen_rejected",
        input: "org.cordis-",
        expected_valid: false,
    },
    PluginIdSpecAnchorCase {
        name: "double_dot_rejected",
        input: "org..cordis",
        expected_valid: false,
    },
    PluginIdSpecAnchorCase {
        name: "uppercase_ascii_rejected",
        input: "org.Cordis.plugin",
        expected_valid: false,
    },
];

const SEMVER_CASES: &[IdentifierAndPathCase] = &[
    IdentifierAndPathCase {
        name: "core_zero",
        input: "0.0.0",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "standard_release",
        input: "1.24.9",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "prerelease_and_build",
        input: "2.0.0-rc.1.alpha-2+build.007.sha-deadbeef",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "build_with_leading_zero_allowed_by_semver2",
        input: "1.0.0+001",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "alphanumeric_prerelease_with_leading_zero_allowed",
        input: "1.0.0-01a",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "empty_rejected",
        input: "",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "v_prefix_rejected",
        input: "v1.0.0",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "two_component_rejected",
        input: "1.0",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "four_component_rejected",
        input: "1.0.0.0",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "leading_zero_major_rejected",
        input: "01.0.0",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "leading_zero_minor_rejected",
        input: "1.02.0",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "leading_zero_patch_rejected",
        input: "1.2.03",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "leading_zero_numeric_prerelease_rejected",
        input: "1.0.0-01",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "empty_prerelease_rejected",
        input: "1.0.0-",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "empty_prerelease_ident_rejected",
        input: "1.0.0-alpha..1",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "empty_build_rejected",
        input: "1.0.0+",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "underscore_in_prerelease_rejected",
        input: "1.0.0-alpha_1",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "underscore_in_build_rejected",
        input: "1.0.0+build_1",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "u64_overflow_major_rejected",
        input: "99999999999999999999999.0.0",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "surrounding_whitespace_rejected",
        input: " 1.0.0 ",
        expected_ok: false,
    },
];

const ENTITLEMENTS_FIELD_CASES: &[EntitlementsFieldCase] = &[
    EntitlementsFieldCase {
        name: "baseline_valid_manifest",
        owner_plugin_id: "org.cordis.weather",
        schema_version: PERMISSIONS_SCHEMA_VERSION,
        defined_permission: Some("org.cordis.weather:query"),
        fs_target: Some("data/foo..bar.db"),
        net_target: Some("api.example.com:443"),
        expected_ok: true,
    },
    EntitlementsFieldCase {
        name: "perturbation_wrong_schema_version",
        owner_plugin_id: "org.cordis.weather",
        schema_version: PERMISSIONS_SCHEMA_VERSION + 1,
        defined_permission: Some("org.cordis.weather:query"),
        fs_target: Some("data/foo..bar.db"),
        net_target: Some("api.example.com:443"),
        expected_ok: false,
    },
    EntitlementsFieldCase {
        name: "perturbation_foreign_owner_namespace",
        owner_plugin_id: "org.cordis.weather",
        schema_version: PERMISSIONS_SCHEMA_VERSION,
        defined_permission: Some("org.other.plugin:query"),
        fs_target: Some("data/foo..bar.db"),
        net_target: Some("api.example.com:443"),
        expected_ok: false,
    },
    EntitlementsFieldCase {
        name: "perturbation_fs_parent_traversal",
        owner_plugin_id: "org.cordis.weather",
        schema_version: PERMISSIONS_SCHEMA_VERSION,
        defined_permission: Some("org.cordis.weather:query"),
        fs_target: Some("data/../escape"),
        net_target: Some("api.example.com:443"),
        expected_ok: false,
    },
    EntitlementsFieldCase {
        name: "perturbation_net_wildcard_target",
        owner_plugin_id: "org.cordis.weather",
        schema_version: PERMISSIONS_SCHEMA_VERSION,
        defined_permission: Some("org.cordis.weather:query"),
        fs_target: Some("data/foo..bar.db"),
        net_target: Some("*.example.com:443"),
        expected_ok: false,
    },
];

const FS_TARGET_CASES: &[FsTargetCase] = &[
    FsTargetCase {
        name: "data_root",
        raw: "data",
        expected_container: Some((ContainerDirKind::Data, None)),
        expected_ok: true,
    },
    FsTargetCase {
        name: "data_intra_segment_dots",
        raw: "data/snapshot..v2.json",
        expected_container: Some((ContainerDirKind::Data, Some("snapshot..v2.json"))),
        expected_ok: true,
    },
    FsTargetCase {
        name: "cache_curdir_normalized",
        raw: "./cache/./tiles/index.bin",
        expected_container: Some((ContainerDirKind::Cache, Some("tiles/index.bin"))),
        expected_ok: true,
    },
    FsTargetCase {
        name: "tmp_root",
        raw: "tmp",
        expected_container: Some((ContainerDirKind::Tmp, None)),
        expected_ok: true,
    },
    FsTargetCase {
        name: "relative_non_container_intra_dots",
        raw: "foo..bar",
        expected_container: None,
        expected_ok: true,
    },
    FsTargetCase {
        name: "absolute_non_container",
        raw: "/var/lib/cordis/blob",
        expected_container: None,
        expected_ok: true,
    },
    FsTargetCase {
        name: "empty_rejected",
        raw: "   ",
        expected_container: None,
        expected_ok: false,
    },
    FsTargetCase {
        name: "bare_curdir_rejected",
        raw: "./.",
        expected_container: None,
        expected_ok: false,
    },
    FsTargetCase {
        name: "parent_traversal_rejected",
        raw: "data/../secret",
        expected_container: None,
        expected_ok: false,
    },
    FsTargetCase {
        name: "backslash_parent_traversal_rejected",
        raw: "data\\..\\secret",
        expected_container: None,
        expected_ok: false,
    },
    FsTargetCase {
        name: "wildcard_rejected",
        raw: "data/*.json",
        expected_container: None,
        expected_ok: false,
    },
    FsTargetCase {
        name: "bidi_override_rejected",
        raw: "data/\u{202E}txt.exe",
        expected_container: None,
        expected_ok: false,
    },
];

#[test]
fn verus_plugin_id_and_manifest_perturbation_tables_hold() {
    let mut failures = Vec::new();

    for row in PLUGIN_ID_SPEC_ANCHOR_CASES {
        let got_bytes = validate_plugin_id_bytes(row.input.as_bytes());
        let got_str = validate_plugin_id(row.input).is_ok();
        if got_bytes != row.expected_valid || got_str != row.expected_valid {
            failures.push(format!(
                "PLUGIN_ID [{}] {:?}: bytes={got_bytes}, str={got_str}, expected={}",
                row.name, row.input, row.expected_valid
            ));
        }
    }

    for row in SEMVER_CASES {
        let got = validate_semver_version(row.input).is_ok();
        if got != row.expected_ok {
            failures.push(format!(
                "SEMVER [{}] {:?}: got={got}, expected={}",
                row.name, row.input, row.expected_ok
            ));
        }
    }

    for row in ENTITLEMENTS_FIELD_CASES {
        let defines = row
            .defined_permission
            .map(|name| {
                vec![PermissionDefinition {
                    name: name.to_owned(),
                    level: PermissionLevel::Normal,
                    description: LocalizedText::Plain("Query forecast".to_owned()),
                }]
            })
            .unwrap_or_default();
        let mut required = Vec::new();
        if let Some(fs_t) = row.fs_target {
            required.push(PermissionRequirement::FsRead {
                targets: vec![fs_t.to_owned()],
                reason: LocalizedText::Plain("Read cache".to_owned()),
            });
        }
        if let Some(net_t) = row.net_target {
            required.push(PermissionRequirement::NetConnect {
                targets: vec![net_t.to_owned()],
                reason: LocalizedText::Plain("Fetch forecast".to_owned()),
                allow_private_ips: false,
            });
        }
        let ent = PermissionEntitlements {
            schema_version: row.schema_version,
            defines,
            required,
            optional: Vec::new(),
        };
        if ent.validate(row.owner_plugin_id).is_ok() != row.expected_ok {
            failures.push(format!(
                "ENTITLEMENTS [{}]: expected_ok={}",
                row.name, row.expected_ok
            ));
        }
    }

    for row in FS_TARGET_CASES {
        let parsed = FsPathTarget::parse(row.raw);
        if parsed.is_ok() != row.expected_ok {
            failures.push(format!(
                "FS_TARGET [{}] {:?}: ok={}, expected={}",
                row.name,
                row.raw,
                parsed.is_ok(),
                row.expected_ok
            ));
            continue;
        }
        if let Ok(target) = parsed {
            let expected_path = row
                .expected_container
                .map(|(k, sub)| (k, sub.map(Path::new)));
            if target.container() != expected_path {
                failures.push(format!(
                    "FS_TARGET container [{}]: got={:?}, expected={:?}",
                    row.name,
                    target.container(),
                    expected_path
                ));
            }
            if target.canonical_display().to_string().is_empty() {
                failures.push(format!("FS_TARGET empty display [{}]", row.name));
            }
            let owned = target.clone().into_path_buf();
            if owned.as_path() != target.as_path() {
                failures.push(format!("FS_TARGET path mismatch [{}]", row.name));
            }
        }
    }

    assert_no_table_failures("verus_plugin_id_and_manifest_perturbation", &failures);
}

// === 3. Boundary & Fail-Closed Table ===

const DECLARED_PERMISSION_CASES: &[IdentifierAndPathCase] = &[
    IdentifierAndPathCase {
        name: "builtin_colon_unscoped",
        input: "fs:read",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "builtin_dot_unscoped",
        input: "fs.read",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "builtin_fs_scoped",
        input: "fs:write:data/foo..bar.json",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "builtin_net_ipv6_scoped",
        input: "net.connect:[::1]:8080",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "builtin_service_scoped",
        input: "service:call:weather.forecast.v1",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "builtin_sys_exec_scoped",
        input: "sys:exec:/usr/bin/git",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "builtin_sys_exec_control_char_rejected",
        input: "sys:exec:/usr/bin/git\n--evil",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "custom_valid",
        input: "org.example.weather:forecast.read",
        expected_ok: true,
    },
    IdentifierAndPathCase {
        name: "empty_rejected",
        input: "",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "missing_colon_rejected",
        input: "custom_without_colon",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "empty_builtin_scope_rejected",
        input: "fs:read:",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "whitespace_padded_rejected",
        input: " fs:read",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "wildcard_rejected",
        input: "fs:read:*",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "unscopable_net_private_with_scope_rejected",
        input: "net:private:10.0.0.1",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "unscopable_native_load_with_scope_rejected",
        input: "sys:native-load:/tmp/a.so",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "unknown_reserved_action_rejected",
        input: "fs:chmod",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "reserved_subnamespace_custom_rejected",
        input: "wasi.http:send",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "fs_traversal_scope_rejected",
        input: "fs:read:data/../etc/passwd",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "net_bad_port_scope_rejected",
        input: "net:connect:example.com:0",
        expected_ok: false,
    },
    IdentifierAndPathCase {
        name: "missing_separator_rejected",
        input: "weather",
        expected_ok: false,
    },
];

#[test]
fn permission_id_and_identifier_boundary_tables_hold() {
    let mut failures = Vec::new();

    for row in DECLARED_PERMISSION_CASES {
        let got_fn = validate_declared_permission_id(row.input).is_ok();
        if got_fn != row.expected_ok {
            failures.push(format!(
                "DECLARED_PERM [{}] {:?}: fn={got_fn}, expected={}",
                row.name, row.input, row.expected_ok
            ));
        }
    }

    if PermissionId::from_str("fs:read").is_err()
        || PermissionId::from_str("").is_ok()
        || PermissionId::from_str("   ").is_ok()
        || PermissionId::from_str("fs:read\0").is_ok()
        || PermissionId::from_str("fs:\u{202E}read").is_ok()
    {
        failures.push("PermissionId::from_str boundary check failed".to_owned());
    }

    let exact_256 = "x".repeat(MAX_IDENTIFIER_BYTES);
    let over_257 = "x".repeat(MAX_IDENTIFIER_BYTES + 1);
    if validate_identifier_256(&exact_256).is_err()
        || validate_identifier_256(&over_257).is_ok()
        || validate_identifier_256("").is_ok()
        || validate_identifier_256(" padded").is_ok()
        || validate_identifier_256("bad\u{202E}id").is_ok()
    {
        failures.push("validate_identifier_256 boundary check failed".to_owned());
    }

    let long_exec = format!("sys:exec:/opt/{}", "a".repeat(260));
    let long_svc = format!("service:call:{}", "a".repeat(257));
    if canonicalize_builtin_permission_domain("net.https") != Some("net:https")
        || split_permission_id("fs.read:data/config.json")
            != Some((
                std::borrow::Cow::Borrowed("fs:read"),
                Some("data/config.json"),
            ))
        || split_permission_id(" fs:read ").is_some()
        || validate_semver_version("1.0.0-0").is_err()
        || validate_semver_version("1.0.+1").is_ok()
        || validate_declared_permission_id(&long_exec).is_err()
        || validate_declared_permission_id(&long_svc).is_ok()
        || validate_declared_permission_id("sys:exec:").is_ok()
        || validate_declared_permission_id("sys:exec: /bin/sh").is_ok()
        || validate_declared_permission_id("fs:read:*").is_ok()
        || validate_declared_permission_id("fs:read:\x07").is_ok()
        || validate_declared_permission_id("fs:read:\u{202E}").is_ok()
        || validate_custom_permission_id("org.example:a:b").is_ok()
        || validate_relative_locales_path("locales/en..US.json").is_err()
        || sanitize_localized_display("a".repeat(MAX_LOCALIZED_TEXT_CHARS + 8).as_str()).len()
            != MAX_LOCALIZED_TEXT_CHARS
    {
        failures.push("auxiliary contract helper check failed".to_owned());
    }

    assert_no_table_failures("permission_id_and_identifier_boundary", &failures);
}

// === 4. Concurrency / SplitMix64 / CountingAlloc Probes ===

#[test]
fn hot_identifier_validators_allocate_zero_heap_memory() {
    let (allocs, ()) = measure_allocations(|| {
        assert!(validate_plugin_id("org.cordis.weather_v2").is_ok());
        assert!(validate_semver_version("1.4.2-rc.1+sha.abcdef").is_ok());
        assert!(validate_identifier_256("weather.forecast.query").is_ok());
        assert!(validate_relative_locales_path("assets/locales/zh-CN.json").is_ok());
        assert_eq!(
            split_permission_id("net.connect:api.example.com:443"),
            Some((
                std::borrow::Cow::Borrowed("net:connect"),
                Some("api.example.com:443")
            ))
        );
        assert_eq!(split_permission_id(""), None);
        assert_eq!(split_permission_id("no_colon"), None);
        assert!(validate_custom_permission_id("no_colon").is_err());
    });

    assert_eq!(
        allocs, 0,
        "hot pure identifier validators must perform 0 heap allocations, saw {allocs}"
    );
}

#[test]
fn splitmix64_differential_oracle_matches_verus_plugin_id() {
    let mut rng = SplitMix64::new(0xC02D_1505_A110_CA7E);
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789._-A/: ";

    for step in 0..512usize {
        let len = (rng.next_u64() as usize) % 70;
        let mut candidate = String::with_capacity(len);
        for _ in 0..len {
            let ch = alphabet[(rng.next_u64() as usize) % alphabet.len()] as char;
            candidate.push(ch);
        }

        let reference_ok = (1..=64).contains(&candidate.len())
            && candidate
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && !candidate.ends_with('.')
            && !candidate.ends_with('-')
            && !candidate.contains("..")
            && candidate.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            });

        assert_eq!(
            validate_plugin_id_bytes(candidate.as_bytes()),
            reference_ok,
            "SplitMix64 step {step} diverged on {candidate:?}"
        );
        assert_eq!(validate_plugin_id(&candidate).is_ok(), reference_ok);
    }
}
