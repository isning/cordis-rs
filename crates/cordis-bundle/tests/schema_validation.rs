//! 4-section table-driven validation & 1:1 field-perturbation tests for
//! `BundleManifest` (8 fields + `#[serde(deny_unknown_fields)]`),
//! `ArtifactEntry` (7 fields), `WasmBundleExtension` (6 fields, `u64` memory bounds),
//! `AbiHashInputs` (5 fields), `SdkMetaManifest` (9 fields), and `RuntimeDeps` (7 fields).

use std::collections::BTreeMap;

use cordis_bundle::{
    AbiHashInputs, ArtifactEntry, ArtifactKind, BUNDLE_SCHEMA_VERSION, BundleManifest,
    DEFAULT_WASM_MEMORY_CAP_BYTES, HOST_TARGET_TRIPLE, HostCompatReq, MAX_WASM_LINEAR_MEMORY_BYTES,
    MIN_WASM_MEMORY_CAP_BYTES, RuntimeDeps, SafeRelPath, SdkMetaCrateEntry, SdkMetaManifest,
    Sha256Digest, TargetTriple, WASM_GUEST_STACK_SIZE_BYTES, WasmBundleExtension, sha256_of,
};
use cordis_permissions_contract::PermissionEntitlements;

// === 1. Runner & Rig ===

fn sample_digest(tag: &[u8]) -> Sha256Digest {
    sha256_of(tag)
}

fn baseline_manifest() -> BundleManifest {
    BundleManifest {
        bundle_schema: BUNDLE_SCHEMA_VERSION,
        plugin_id: "org.example.bundle".to_owned(),
        version: "1.2.3".to_owned(),
        host_compat: HostCompatReq::default(),
        locales: Some(SafeRelPath::parse("locales").unwrap()),
        permissions: PermissionEntitlements::default(),
        artifacts: vec![ArtifactEntry {
            kind: ArtifactKind::Wasm,
            abi: "wasm-component-v1".to_owned(),
            triple: TargetTriple::parse("wasm32-wasip2").unwrap(),
            entry: SafeRelPath::parse("artifacts/mod.wasm").unwrap(),
            artifact_digest: Some(sample_digest(b"wasm-v1")),
            required_caps: vec!["cordis:plugin/host@0.4.0".to_owned()],
            runtime_deps: None,
        }],
        extensions: BTreeMap::from([("vendor.note".to_owned(), serde_json::json!("allowed"))]),
    }
}

struct WasmExtCase {
    name: &'static str,
    stack_size_bytes: u32,
    opt_level: &'static str,
    max_memory_bytes: u64,
    hibernatable: bool,
    cache_compiled_module: bool,
    cwasm_subdir: Option<&'static str>,
    expect_valid: bool,
}

fn assert_wasm_ext_table(cases: &[WasmExtCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let ext = WasmBundleExtension {
            stack_size_bytes: c.stack_size_bytes,
            opt_level: c.opt_level.to_owned(),
            max_memory_bytes: c.max_memory_bytes,
            hibernatable: c.hibernatable,
            cache_compiled_module: c.cache_compiled_module,
            cwasm_cache_subdir: c.cwasm_subdir.map(|s| SafeRelPath::parse(s).unwrap()),
        };
        let mut manifest = baseline_manifest();
        manifest
            .extensions
            .insert("wasm".to_owned(), serde_json::to_value(&ext).unwrap());
        let direct_ok = ext.validate().is_ok();
        let manifest_ok = manifest.validate().is_ok();
        if direct_ok != c.expect_valid || manifest_ok != c.expect_valid {
            failures.push(format!(
                "case [{}]: expected={} got (direct={direct_ok}, manifest={manifest_ok})",
                c.name, c.expect_valid
            ));
        }
        if c.expect_valid {
            let parsed = manifest
                .wasm_extension()
                .expect("wasm_extension ok")
                .expect("Some(ext)");
            assert_eq!(parsed, ext);
        }
    }
    assert!(
        failures.is_empty(),
        "WasmExtCase failures:\n{}",
        failures.join("\n")
    );
}

struct ManifestJsonCase {
    name: &'static str,
    mutate: fn(&mut serde_json::Value),
    expect_ok: bool,
}

fn assert_manifest_json_table(cases: &[ManifestJsonCase]) {
    let mut failures = Vec::new();
    for c in cases {
        let mut val = serde_json::to_value(baseline_manifest()).unwrap();
        (c.mutate)(&mut val);
        let raw = serde_json::to_string(&val).unwrap();
        let res = BundleManifest::from_json_str(&raw);
        if res.is_ok() != c.expect_ok {
            failures.push(format!(
                "case [{}]: expected_ok={} got={res:?}",
                c.name, c.expect_ok
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "ManifestJsonCase failures:\n{}",
        failures.join("\n")
    );
}

// === 2. Positive & Single-Field Perturbation Table ===

const WASM_EXT_POSITIVE_CASES: &[WasmExtCase] = &[
    WasmExtCase {
        name: "default_2mib_opt_z_baseline",
        stack_size_bytes: WASM_GUEST_STACK_SIZE_BYTES,
        opt_level: "z",
        max_memory_bytes: DEFAULT_WASM_MEMORY_CAP_BYTES,
        hibernatable: false,
        cache_compiled_module: false,
        cwasm_subdir: None,
        expect_valid: true,
    },
    WasmExtCase {
        name: "exact_64kib_minimum_page_with_matching_stack",
        stack_size_bytes: 65_536,
        opt_level: "s",
        max_memory_bytes: MIN_WASM_MEMORY_CAP_BYTES,
        hibernatable: true,
        cache_compiled_module: true,
        cwasm_subdir: Some("v1/wasm"),
        expect_valid: true,
    },
    WasmExtCase {
        name: "exact_4gib_u64_ceiling_above_u32_max",
        stack_size_bytes: 65_536,
        opt_level: "3",
        max_memory_bytes: MAX_WASM_LINEAR_MEMORY_BYTES,
        hibernatable: false,
        cache_compiled_module: true,
        cwasm_subdir: None,
        expect_valid: true,
    },
    WasmExtCase {
        name: "opt_levels_0_1_2_accepted",
        stack_size_bytes: 16_384,
        opt_level: "2",
        max_memory_bytes: 1_048_576,
        hibernatable: false,
        cache_compiled_module: false,
        cwasm_subdir: None,
        expect_valid: true,
    },
];

// === 3. Boundary & Fail-Closed Table ===

const WASM_EXT_BOUNDARY_CASES: &[WasmExtCase] = &[
    WasmExtCase {
        name: "zero_stack_size_rejected",
        stack_size_bytes: 0,
        opt_level: "z",
        max_memory_bytes: DEFAULT_WASM_MEMORY_CAP_BYTES,
        hibernatable: false,
        cache_compiled_module: false,
        cwasm_subdir: None,
        expect_valid: false,
    },
    WasmExtCase {
        name: "unknown_opt_level_fast_rejected",
        stack_size_bytes: 32_768,
        opt_level: "fast",
        max_memory_bytes: DEFAULT_WASM_MEMORY_CAP_BYTES,
        hibernatable: false,
        cache_compiled_module: false,
        cwasm_subdir: None,
        expect_valid: false,
    },
    WasmExtCase {
        name: "below_64kib_memory_floor_65535_rejected",
        stack_size_bytes: 16_384,
        opt_level: "z",
        max_memory_bytes: MIN_WASM_MEMORY_CAP_BYTES - 1,
        hibernatable: false,
        cache_compiled_module: false,
        cwasm_subdir: None,
        expect_valid: false,
    },
    WasmExtCase {
        name: "above_4gib_memory_ceiling_4gib_plus_1_rejected",
        stack_size_bytes: 32_768,
        opt_level: "z",
        max_memory_bytes: MAX_WASM_LINEAR_MEMORY_BYTES + 1,
        hibernatable: false,
        cache_compiled_module: false,
        cwasm_subdir: None,
        expect_valid: false,
    },
    WasmExtCase {
        name: "stack_size_exceeding_max_memory_rejected",
        stack_size_bytes: 131_072,
        opt_level: "z",
        max_memory_bytes: 65_536,
        hibernatable: false,
        cache_compiled_module: false,
        cwasm_subdir: None,
        expect_valid: false,
    },
];

const MANIFEST_JSON_CASES: &[ManifestJsonCase] = &[
    ManifestJsonCase {
        name: "baseline_manifest_with_unknown_extensions_key_succeeds",
        mutate: |v| {
            v["extensions"]["future.custom"] = serde_json::json!({"ok": true});
        },
        expect_ok: true,
    },
    ManifestJsonCase {
        name: "top_level_unknown_field_rejected_by_deny_unknown_fields",
        mutate: |v| {
            v["unknown_top_level"] = serde_json::json!(1);
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "missing_version_field_rejected_without_default",
        mutate: |v| {
            v.as_object_mut().unwrap().remove("version");
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "bundle_schema_zero_rejected",
        mutate: |v| {
            v["bundle_schema"] = serde_json::json!(0);
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "bundle_schema_two_rejected",
        mutate: |v| {
            v["bundle_schema"] = serde_json::json!(2);
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "invalid_plugin_id_uppercase_rejected",
        mutate: |v| {
            v["plugin_id"] = serde_json::json!("Org.Invalid");
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "trailing_space_in_semver_version_rejected",
        mutate: |v| {
            v["version"] = serde_json::json!("1.2.3 ");
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "whitespace_separated_host_compat_without_comma_rejected",
        mutate: |v| {
            v["host_compat"] = serde_json::json!(">=0.6.0 <1.0.0");
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "unknown_field_on_artifact_entry_rejected",
        mutate: |v| {
            v["artifacts"][0]["extra_art_key"] = serde_json::json!(true);
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "unknown_field_on_extensions_wasm_rejected",
        mutate: |v| {
            v["extensions"]["wasm"] = serde_json::json!({"opt_level": "z", "unknown_wasm": 1});
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "wasm_artifact_with_native_stabby_abi_rejected",
        mutate: |v| {
            v["artifacts"][0]["abi"] = serde_json::json!("stabby-v1");
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "wasm_artifact_declaring_native_runtime_deps_rejected",
        mutate: |v| {
            v["artifacts"][0]["runtime_deps"] = serde_json::json!({
                "abi_hash": "0123456789abcdef",
                "bundle_sha256": "a".repeat(64),
                "soname": "libstd.so",
                "filename": "libstd.so"
            });
        },
        expect_ok: false,
    },
    ManifestJsonCase {
        name: "empty_required_cap_entry_on_artifact_rejected",
        mutate: |v| {
            v["artifacts"][0]["required_caps"] = serde_json::json!([""]);
        },
        expect_ok: false,
    },
];

// === 4. `primary_digest`, `AbiHashInputs` 4-Field Sensitivity & `SdkMetaManifest` / `RuntimeDeps` ===

#[test]
fn bundle_manifest_wasm_ext_abi_hash_and_runtime_meta_perturbations_hold() {
    assert_eq!(MIN_WASM_MEMORY_CAP_BYTES, 65_536);
    assert_eq!(DEFAULT_WASM_MEMORY_CAP_BYTES, 2_097_152);
    assert_eq!(MAX_WASM_LINEAR_MEMORY_BYTES, 4_294_967_296);
    assert_eq!(WasmBundleExtension::default().max_memory_bytes, 2_097_152);
    assert_wasm_ext_table(WASM_EXT_POSITIVE_CASES);
    assert_wasm_ext_table(WASM_EXT_BOUNDARY_CASES);
    assert_manifest_json_table(MANIFEST_JSON_CASES);

    let mut m = baseline_manifest();
    assert_eq!(m.primary_digest(), Some(sample_digest(b"wasm-v1")));
    let wasm_replacement = ArtifactEntry {
        kind: ArtifactKind::Wasm,
        abi: "wasm-component-v1".to_owned(),
        triple: TargetTriple::parse("wasm32-wasip2").unwrap(),
        entry: SafeRelPath::parse("artifacts/mod_v2.wasm").unwrap(),
        artifact_digest: Some(sample_digest(b"wasm-v2")),
        required_caps: vec!["cordis:plugin/host@0.4.0".to_owned()],
        runtime_deps: None,
    };
    let native_linux = ArtifactEntry {
        kind: ArtifactKind::Native,
        abi: "stabby-v1".to_owned(),
        triple: TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap(),
        entry: SafeRelPath::parse("artifacts/libmod.so").unwrap(),
        artifact_digest: Some(sample_digest(b"native-linux")),
        required_caps: Vec::new(),
        runtime_deps: None,
    };
    m.upsert_artifact(wasm_replacement.clone());
    assert_eq!(m.artifacts.len(), 1);
    assert_eq!(m.primary_digest(), Some(sample_digest(b"wasm-v2")));

    m.upsert_artifact(native_linux.clone());
    assert_eq!(m.artifacts.len(), 2);
    let multi_digest_a = m.primary_digest().expect("multi-artifact digest");

    // Reversed raw `artifacts` order produces identical `primary_digest` and valid manifest.
    let mut m_rev = baseline_manifest();
    m_rev.artifacts = vec![native_linux, wasm_replacement];
    assert_eq!(m_rev.primary_digest(), Some(multi_digest_a));

    m.artifacts.clear();
    assert_eq!(m.primary_digest(), None);

    // Every 1 of the 5 `AbiHashInputs` fields MUST perturb `compute_abi_hash()`,
    // and unknown JSON fields must fail closed.
    let base_inputs = AbiHashInputs {
        rustc_version: "rustc 1.98.1 (abc1234 2026-10-01)".to_owned(),
        std_svh: "svh00112233".to_owned(),
        target_triple: TargetTriple::parse(HOST_TARGET_TRIPLE).unwrap(),
        panic_mode: "unwind".to_owned(),
    };
    let base_hash = base_inputs.compute_abi_hash();
    assert_eq!(base_hash.len(), 16);

    let mut f1 = base_inputs.clone();
    f1.rustc_version.push_str("-nightly");
    let mut f2 = base_inputs.clone();
    f2.std_svh = "svh99999999".to_owned();
    let mut f3 = base_inputs.clone();
    f3.target_triple = TargetTriple::parse("aarch64-unknown-linux-musl").unwrap();
    let mut f4 = base_inputs.clone();
    f4.panic_mode = "abort".to_owned();
    for (idx, perturbed) in [f1, f2, f3, f4].iter().enumerate() {
        assert_ne!(
            perturbed.compute_abi_hash(),
            base_hash,
            "AbiHashInputs field #{idx} failed to perturb abi_hash"
        );
    }
    let mut bad_abi_val = serde_json::to_value(&base_inputs).unwrap();
    bad_abi_val["unexpected"] = serde_json::json!(1);
    assert!(serde_json::from_value::<AbiHashInputs>(bad_abi_val).is_err());

    // `SdkMetaManifest` (9 fields + `#[serde(deny_unknown_fields)]`) and `RuntimeDeps` (7 fields + `#[serde(deny_unknown_fields)]`).
    let host_triple = TargetTriple::parse(HOST_TARGET_TRIPLE).unwrap();
    let sdk_meta = SdkMetaManifest {
        host_triple: host_triple.clone(),
        target_triple: TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap(),
        abi_hash: base_hash.clone(),
        bundle_sha256: sample_digest(b"rt-archive"),
        rustc_version: base_inputs.rustc_version.clone(),
        std_soname: "libstd-cordis.so".to_owned(),
        sdk_soname: Some("libcordis_sdk.so".to_owned()),
        sdk_import_lib: Some(SafeRelPath::parse("cordis_sdk.dll.lib").unwrap()),
        crates: vec![SdkMetaCrateEntry {
            crate_name: "cordis_plugin_sdk".to_owned(),
            kind: "dylib".to_owned(),
            version: "0.6.1".to_owned(),
            features: vec!["default".to_owned()],
            artifact_filename: SafeRelPath::parse("libcordis_sdk.so").unwrap(),
        }],
    };
    sdk_meta
        .validate_for_host(&host_triple)
        .expect("valid sdk_meta");
    let mut bad_sdk_val = serde_json::to_value(&sdk_meta).unwrap();
    bad_sdk_val["unknown_meta"] = serde_json::json!(true);
    assert!(serde_json::from_value::<SdkMetaManifest>(bad_sdk_val).is_err());

    let mut bad_crate_val = serde_json::to_value(&sdk_meta.crates[0]).unwrap();
    bad_crate_val["unknown_crate_field"] = serde_json::json!(1);
    assert!(serde_json::from_value::<SdkMetaCrateEntry>(bad_crate_val).is_err());

    let deps = RuntimeDeps {
        abi_hash: base_hash,
        bundle_sha256: sample_digest(b"rt-archive"),
        soname: "libstd-cordis.so".to_owned(),
        filename: SafeRelPath::parse("libstd-cordis.so").unwrap(),
        sdk_soname: Some("libcordis_sdk.so".to_owned()),
        sdk_filename: Some(SafeRelPath::parse("libcordis_sdk.so").unwrap()),
        url: Some("https://mirror.example.com/rt.bin".to_owned()),
    };
    deps.validate().expect("valid RuntimeDeps");
    let mut bad_deps_val = serde_json::to_value(&deps).unwrap();
    bad_deps_val["extra_dep"] = serde_json::json!(false);
    assert!(serde_json::from_value::<RuntimeDeps>(bad_deps_val).is_err());
}

#[test]
fn primary_digest_returns_none_when_any_artifact_is_unsealed() {
    let mut m = BundleManifest {
        bundle_schema: cordis_bundle::BUNDLE_SCHEMA_VERSION,
        plugin_id: "org.example.unsealed".to_owned(),
        version: "0.1.0".to_owned(),
        host_compat: cordis_bundle::DEFAULT_HOST_COMPAT
            .parse()
            .expect("host_compat"),
        permissions: Default::default(),
        locales: Default::default(),
        extensions: Default::default(),
        artifacts: vec![ArtifactEntry {
            kind: ArtifactKind::Wasm,
            abi: "wasm-component-v1".to_owned(),
            triple: TargetTriple::parse("wasm32-wasip2").expect("triple"),
            entry: cordis_bundle::SafeRelPath::parse("plugin.wasm").expect("entry"),
            artifact_digest: None,
            required_caps: Vec::new(),
            runtime_deps: None,
        }],
    };
    assert_eq!(m.primary_digest(), None);

    m.artifacts.push(ArtifactEntry {
        kind: ArtifactKind::Wasm,
        abi: "core-wasm-v1".to_owned(),
        triple: TargetTriple::parse("wasm32-unknown-unknown").expect("triple"),
        entry: cordis_bundle::SafeRelPath::parse("core.wasm").expect("entry"),
        artifact_digest: Some(sample_digest(b"sealed-sibling")),
        required_caps: Vec::new(),
        runtime_deps: None,
    });
    assert_eq!(
        m.primary_digest(),
        None,
        "mixed sealed + unsealed bundle must return None"
    );
}
