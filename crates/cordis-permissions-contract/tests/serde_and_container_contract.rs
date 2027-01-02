//! 4-section table-driven tests for permission contract upgrades in `cordis-permissions-contract`:
//! - `ContainerDirs::try_new` & validated `Deserialize` (rejecting empty/relative/unknown fields)
//! - Fail-closed `PermissionId` `Deserialize`
//! - Zero-intermediate-`String` BCP 47 `LocalizedText::resolve` subtag priority matching
//! - `#[serde(deny_unknown_fields)]` & required `schema_version` across entitlement DTOs

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use cordis_permissions_contract::{ContainerDirKind, ContainerDirs, LocalizedText, PermissionId};
#[cfg(feature = "serde")]
use cordis_permissions_contract::{
    FsScopeRule, PermissionDefinition, PermissionEntitlements, PermissionRequirement,
};

// === 1. Runner & Rig ===

struct CountingAlloc;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates to `std::alloc::System` while counting allocations on the armed thread.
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

struct Bcp47Case {
    name: &'static str,
    requested_locale: &'static str,
    expected: &'static str,
}

fn assert_bcp47_table(map: &LocalizedText, cases: &[Bcp47Case]) {
    let mut failures = Vec::new();
    for c in cases {
        let got = map.resolve(c.requested_locale);
        if got != c.expected {
            failures.push(format!(
                "case [{}]: locale={:?} expected={:?} got={got:?}",
                c.name, c.requested_locale, c.expected
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "Bcp47Case failures:\n{}",
        failures.join("\n")
    );
}

// === 2. Positive & Single-Field Perturbation Table ===

const BCP47_RESOLUTION_CASES: &[Bcp47Case] = &[
    Bcp47Case {
        name: "exact_case_insensitive_underscore_tag_wins",
        requested_locale: "ZH_cn",
        expected: "简体中文说明",
    },
    Bcp47Case {
        name: "exact_zh_tw_wins_over_earlier_zh_hk_and_zh_cn",
        requested_locale: "zh-TW",
        expected: "繁體中文說明",
    },
    Bcp47Case {
        name: "primary_subtag_matches_regional_variant",
        requested_locale: "fr-CA",
        expected: "Description française",
    },
    Bcp47Case {
        name: "unmatched_locale_falls_back_to_en",
        requested_locale: "de-DE",
        expected: "English fallback",
    },
    Bcp47Case {
        name: "empty_locale_falls_back_to_en",
        requested_locale: "   ",
        expected: "English fallback",
    },
];

#[test]
fn container_dirs_try_new_and_bcp47_localized_text_tables_hold() {
    let base = std::env::temp_dir();
    let d = base.join("cordis_contract_data");
    let c = base.join("cordis_contract_cache");
    let t = base.join("cordis_contract_tmp");

    let dirs = ContainerDirs::try_new(&d, &c, &t).expect("absolute paths must succeed");
    dirs.validate()
        .expect("validated ContainerDirs must pass validate()");
    assert_eq!(dirs.get(ContainerDirKind::Data), d.as_path());
    assert_eq!(dirs.get(ContainerDirKind::Cache), c.as_path());
    assert_eq!(dirs.get(ContainerDirKind::Tmp), t.as_path());

    #[cfg(feature = "serde")]
    {
        let json = serde_json::to_string(&dirs).expect("serialize ContainerDirs");
        let back: ContainerDirs = serde_json::from_str(&json).expect("deserialize ContainerDirs");
        assert_eq!(back, dirs);
    }

    let map = LocalizedText::Map(BTreeMap::from([
        ("en".to_owned(), "English fallback".to_owned()),
        ("fr".to_owned(), "Description française".to_owned()),
        ("zh-CN".to_owned(), "简体中文说明".to_owned()),
        ("zh-HK".to_owned(), "粵語繁體說明".to_owned()),
        ("zh-TW".to_owned(), "繁體中文說明".to_owned()),
    ]));
    assert_bcp47_table(&map, BCP47_RESOLUTION_CASES);

    // Equal-rank tie-breaker must deterministically retain the first matching BTreeMap entry.
    let tie_map = LocalizedText::Map(BTreeMap::from([
        ("de-DE".to_owned(), "Deutsch-first".to_owned()),
        ("es-ES".to_owned(), "Español-second".to_owned()),
    ]));
    assert_eq!(tie_map.resolve("ko-KR"), "Deutsch-first");

    let no_en = LocalizedText::Map(BTreeMap::from([
        (String::new(), "ignored-empty".to_owned()),
        ("ja-JP".to_owned(), "日本語".to_owned()),
    ]));
    assert_eq!(no_en.resolve("ja"), "日本語");
    let empty_map = LocalizedText::Map(BTreeMap::new());
    assert_eq!(empty_map.resolve("en"), "");
}

// === 3. Boundary & Fail-Closed Table ===

#[test]
fn container_dirs_permission_id_and_entitlement_dtos_fail_closed_on_serde() {
    let abs = std::env::temp_dir().join("cordis_abs");
    // Empty or relative paths rejected in `try_new`, `validate`, and `Deserialize` across all 3 fields.
    for (bad_d, bad_c, bad_t) in [
        (PathBuf::new(), abs.clone(), abs.clone()),
        (abs.clone(), PathBuf::from("rel/cache"), abs.clone()),
        (abs.clone(), abs.clone(), PathBuf::from("./tmp")),
    ] {
        assert!(ContainerDirs::try_new(&bad_d, &bad_c, &bad_t).is_err());
        let unchecked = ContainerDirs {
            data_dir: bad_d.clone(),
            cache_dir: bad_c.clone(),
            tmp_dir: bad_t.clone(),
        };
        assert!(unchecked.validate().is_err());
        #[cfg(feature = "serde")]
        {
            let raw = serde_json::json!({
                "data_dir": bad_d,
                "cache_dir": bad_c,
                "tmp_dir": bad_t,
            });
            assert!(serde_json::from_value::<ContainerDirs>(raw).is_err());
        }
    }

    assert_eq!(
        PermissionId::try_from("db.sqlite:write".to_owned())
            .expect("valid PermissionId::try_from")
            .as_str(),
        "db.sqlite:write"
    );
    for bad_pid in ["", "   ", "a\0b", "sys:exec\n", "sys:exec\u{202E}"] {
        assert!(
            PermissionId::try_from(bad_pid.to_owned()).is_err(),
            "PermissionId::try_from must reject {bad_pid:?}"
        );
    }

    #[cfg(feature = "serde")]
    {
        let unknown_dirs = serde_json::json!({
            "data_dir": abs,
            "cache_dir": abs,
            "tmp_dir": abs,
            "extra": "/tmp",
        });
        assert!(serde_json::from_value::<ContainerDirs>(unknown_dirs).is_err());

        // `PermissionId` `Deserialize` rejects empty, whitespace, NUL, and control chars.
        assert_eq!(
            serde_json::from_str::<PermissionId>(r#""db.sqlite:write""#)
                .unwrap()
                .as_str(),
            "db.sqlite:write"
        );
        for bad_pid in [r#""""#, r#""   ""#, r#""a\u0000b""#, r#""sys:exec\n""#] {
            assert!(
                serde_json::from_str::<PermissionId>(bad_pid).is_err(),
                "PermissionId must reject {bad_pid}"
            );
        }

        // `#[serde(deny_unknown_fields)]` and required `schema_version` on entitlement structs.
        assert!(serde_json::from_str::<PermissionEntitlements>(r#"{"defines":[]}"#).is_err());
        assert!(
            serde_json::from_str::<PermissionEntitlements>(r#"{"schema_version":1,"unknown":[]}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<PermissionDefinition>(
                r#"{"name":"demo:act","level":"normal","extra":1}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<FsScopeRule>(r#"{"mode":"read","path":"data","extra":true}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<PermissionRequirement>(
                r#"{"domain":"fs.read","targets":["data"],"allow_private_ips":false}"#
            )
            .is_err()
        );
    }
}

// === 4. Zero-Intermediate-Allocation BCP 47 Matching Probe ===

#[test]
fn bcp47_resolve_allocates_only_the_single_sanitized_output_string() {
    let mut entries = BTreeMap::new();
    for tag in [
        "ar-SA", "de-DE", "en-GB", "es-MX", "fr-FR", "ja-JP", "ko-KR", "zh-CN",
    ] {
        entries.insert(tag.to_owned(), format!("desc-{tag}"));
    }
    let text = LocalizedText::Map(entries);

    let (allocs, resolved) = measure_allocations(|| text.resolve("ZH_cn"));
    assert_eq!(resolved, "desc-zh-CN");
    assert_eq!(
        allocs, 1,
        "expected exactly 1 allocation (final sanitized String; 0 intermediate tag Strings), got {allocs}"
    );
}
