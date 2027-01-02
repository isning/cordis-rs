//! Unit tests for manifest/bundle loading, locale catalog confinement, and BCP 47 fallback.

use std::fs;
use std::path::Path;

use cordis_bundle::SafeRelPath;

use super::{
    LoadedManifestInput, bcp47_fallback_candidates, load_bundle, load_locale_catalog,
    load_manifest, load_manifest_or_bundle,
};

struct ManifestInputRoutingCase {
    name: &'static str,
    file_name: &'static str,
    json: &'static str,
    expect_load_manifest_ok: bool,
    expect_load_bundle_ok: bool,
    expect_or_bundle_variant: Option<&'static str>,
}

const VALID_PLUGIN_JSON: &str = r#"{
    "plugin_id": "example.hello",
    "version": "1.2.3",
    "permissions": {
        "schema_version": 1,
        "defines": [],
        "required": [],
        "optional": []
    }
}"#;

const VALID_BUNDLE_JSON: &str = r#"{
    "bundle_schema": 1,
    "plugin_id": "example.hello",
    "version": "1.2.3",
    "host_compat": ">=0.1.0, <1.0.0",
    "permissions": {
        "schema_version": 1,
        "defines": [],
        "required": [],
        "optional": []
    },
    "artifacts": [
        {
            "target": "wasm",
            "abi": "wasm-component-v1",
            "triple": "wasm32-wasip2",
            "entry": "artifacts/wasm/wasm32-wasip2/hello.wasm"
        }
    ]
}"#;

#[test]
fn manifest_input_routing_matrix() {
    let cases = [
        ManifestInputRoutingCase {
            name: "source_manifest",
            file_name: "cordis.plugin.json",
            json: VALID_PLUGIN_JSON,
            expect_load_manifest_ok: true,
            expect_load_bundle_ok: false,
            expect_or_bundle_variant: Some("source"),
        },
        ManifestInputRoutingCase {
            name: "bundle_manifest",
            file_name: "cordis.bundle.json",
            json: VALID_BUNDLE_JSON,
            expect_load_manifest_ok: false,
            expect_load_bundle_ok: true,
            expect_or_bundle_variant: Some("bundle"),
        },
        ManifestInputRoutingCase {
            name: "malformed_json",
            file_name: "bad.json",
            json: "{ not valid json",
            expect_load_manifest_ok: false,
            expect_load_bundle_ok: false,
            expect_or_bundle_variant: None,
        },
    ];

    let tmp = tempfile::tempdir().expect("tempdir");
    for case in cases {
        let path = tmp.path().join(case.file_name);
        fs::write(&path, case.json).expect("write fixture");

        assert_eq!(
            load_manifest(&path).is_ok(),
            case.expect_load_manifest_ok,
            "load_manifest mismatch for {}",
            case.name
        );
        assert_eq!(
            load_bundle(&path).is_ok(),
            case.expect_load_bundle_ok,
            "load_bundle mismatch for {}",
            case.name
        );
        let got = load_manifest_or_bundle(&path);
        match case.expect_or_bundle_variant {
            Some("source") => assert!(
                matches!(got, Ok(LoadedManifestInput::Source(_))),
                "expected Source variant for {}",
                case.name
            ),
            Some("bundle") => assert!(
                matches!(got, Ok(LoadedManifestInput::Bundle(_))),
                "expected Bundle variant for {}",
                case.name
            ),
            Some(other) => panic!("unexpected variant expectation {other}"),
            None => assert!(got.is_err(), "expected Err for {}", case.name),
        }
    }
}

#[test]
fn bcp47_fallback_order_and_posix_stripping() {
    assert_eq!(
        bcp47_fallback_candidates("zh_Hant_TW.UTF-8@formal"),
        vec!["zh-hant-tw", "zh-hant", "zh", "default", "en"]
    );
    assert_eq!(bcp47_fallback_candidates("en"), vec!["en", "default"]);
}

#[cfg(unix)]
#[test]
fn load_locale_catalog_rejects_symlink_directory() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = tmp.path().join("cordis.plugin.json");
    fs::write(&manifest, VALID_PLUGIN_JSON).expect("write manifest");
    let link = tmp.path().join("locales");
    symlink(Path::new("."), &link).expect("create symlink");

    let rel = SafeRelPath::parse("locales").expect("valid rel path");
    let err = load_locale_catalog(&manifest, Some(&rel), "en").unwrap_err();
    assert!(
        err.contains("unsafe locales directory") || err.contains("symlink"),
        "unexpected error: {err}"
    );
}

#[test]
fn missing_version_reports_actionable_diagnostic() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest = tmp.path().join("cordis.plugin.json");
    fs::write(
        &manifest,
        r#"{"plugin_id":"example.hello","permissions":{"schema_version":1,"defines":[],"required":[],"optional":[]}}"#,
    )
    .expect("write manifest without version");

    let err = load_manifest(&manifest).unwrap_err();
    assert!(
        err.contains("missing required 'version' field"),
        "expected explicit missing-version diagnostic, got: {err}"
    );
}
