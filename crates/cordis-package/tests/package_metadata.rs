//! Public package metadata reader behavior against real and adversarial manifests.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use cordis_package::{
    ExportTarget, PackageError, PackageKind, PackageReader, PackageSource, Sha256Digest,
};

type ErrorPredicate = fn(&PackageError) -> bool;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn root_conditions(target: &ExportTarget) -> Vec<(&str, &str)> {
    let ExportTarget::Conditions(conditions) = target else {
        panic!("expected conditional export target");
    };
    conditions
        .iter()
        .map(|condition| {
            let ExportTarget::Path(path) = condition.target() else {
                panic!("expected path target for {}", condition.name());
            };
            (condition.name(), path.as_str())
        })
        .collect()
}

#[test]
fn reads_unmodified_cordis_package_metadata() {
    let package = PackageReader::new()
        .read(PackageSource::path(&fixture(
            "official-cordis-core/package.json",
        )))
        .expect("the pinned Cordis package should parse directly");

    assert_eq!(package.name(), "cordis");
    assert_eq!(package.version(), Some("4.0.0-rc.13"));
    assert_eq!(package.kind(), PackageKind::Module);
    assert_eq!(
        package.main_entry().map(|path| path.as_str()),
        Some("./lib/index.js")
    );
    assert_eq!(
        package.identity().manifest_sha256().to_string(),
        "da3939f1925372b6258726f5041c241a38413e39baffa5b852dc207e7d83cd29"
    );
    assert_eq!(
        package
            .exports()
            .iter()
            .map(|(subpath, _)| subpath.as_str())
            .collect::<Vec<_>>(),
        vec![".", "./src/*", "./package.json"]
    );
    assert_eq!(
        root_conditions(package.exports().root().expect("root export")),
        vec![("types", "./lib/index.d.ts"), ("default", "./lib/index.js")]
    );
    assert_eq!(
        package.dependencies()["@standard-schema/spec"].requirement(),
        "^1.1.0"
    );
    assert!(package.peer_dependencies()["@cordisjs/fs"].optional());
}

#[test]
fn preserves_existing_cordis_and_dsh_declarations_without_interpreting_them() {
    let reader = PackageReader::new()
        .capture_extension("cordis")
        .capture_extension("dsh");
    let cordis = reader
        .read(PackageSource::path(&fixture(
            "cordis-package-manager-0.1.0.package.json",
        )))
        .expect("the pinned Cordis plugin should parse directly");
    let dsh = reader
        .read(PackageSource::path(&fixture(
            "dsh-ui-session-0.2.2-rc.1.package.json",
        )))
        .expect("the pinned DSH plugin should parse directly");

    assert_eq!(
        cordis.extension("cordis").expect("Cordis declaration")["description"]["en"],
        "Package Manager"
    );
    assert!(cordis.extension("dsh").is_none());
    assert!(!cordis.exports().is_declared());
    assert!(cordis.exports().root().is_none());
    assert_eq!(
        cordis.identity().manifest_sha256().to_string(),
        "4fbe48960a343b7787dc8182e7a43f060ce443aded378eed9cf51bccc8c6d033"
    );

    let dsh_declaration = dsh.extension("dsh").expect("DSH declaration");
    assert_eq!(dsh_declaration["client"]["platform"], "web");
    assert_eq!(
        dsh_declaration["client"]["inject"]
            .as_array()
            .expect("inject list")
            .len(),
        4
    );
    assert_eq!(
        dsh.identity().manifest_sha256().to_string(),
        "f495cfc8eaffd9c88f8cb77c4a84b262cf1ffae4aa513789c5ebac2fc526047f"
    );
    assert_eq!(
        dsh.exports()
            .iter()
            .map(|(subpath, _)| subpath.as_str())
            .collect::<Vec<_>>(),
        vec![
            ".",
            "./client",
            "./src/*",
            "./package.json",
            "./locale/*.json"
        ]
    );
    assert_eq!(
        root_conditions(dsh.exports().get("./client").expect("client export")),
        vec![
            ("types", "./lib/types/client/index.d.ts"),
            ("default", "./lib/client.js")
        ]
    );
    assert_eq!(
        dsh.peer_dependencies()["@deepseek-ai/cordis"].requirement(),
        "workspace:~"
    );
}

#[test]
fn normalizes_exports_without_choosing_runtime_conditions() {
    let reader = PackageReader::new();
    let string = reader
        .read(PackageSource::bytes(
            br#"{"name":"plain","exports":"./index.js"}"#,
        ))
        .expect("string exports");
    let conditional = reader
        .read(PackageSource::bytes(br#"{"name":"conditions","exports":{"browser":"./browser.js","import":["./esm.js",null],"default":"./index.js"}}"#))
        .expect("conditional exports");
    let subpaths = reader
        .read(PackageSource::bytes(br#"{"name":"subpaths","exports":{".":"./index.js","./private":null,"./feature/*":"./feature/*.js"}}"#))
        .expect("subpath exports");
    let empty = reader
        .read(PackageSource::bytes(br#"{"name":"closed","exports":{}}"#))
        .expect("an empty exports map is valid");
    let entries = reader
        .read(PackageSource::bytes(br#"{"name":"entries","type":"commonjs","module":"dist/index.mjs","main":"dist/index.cjs"}"#))
        .expect("legacy package entries");

    assert!(matches!(
        string.exports().root(),
        Some(ExportTarget::Path(path)) if path.as_str() == "./index.js"
    ));
    let ExportTarget::Conditions(conditions) = conditional.exports().root().expect("root") else {
        panic!("expected ordered conditions");
    };
    assert_eq!(
        conditions
            .iter()
            .map(|condition| condition.name())
            .collect::<Vec<_>>(),
        vec!["browser", "import", "default"]
    );
    assert!(matches!(
        conditions[1].target(),
        ExportTarget::Alternatives(targets)
            if matches!(targets.as_slice(), [ExportTarget::Path(_), ExportTarget::Blocked])
    ));
    assert!(matches!(
        subpaths.exports().get("./private"),
        Some(ExportTarget::Blocked)
    ));
    assert!(empty.exports().is_declared());
    assert!(empty.exports().root().is_none());
    assert_eq!(entries.kind(), PackageKind::CommonJs);
    assert_eq!(
        entries.module_entry().map(|path| path.as_str()),
        Some("./dist/index.mjs")
    );
    assert_eq!(
        entries.main_entry().map(|path| path.as_str()),
        Some("./dist/index.cjs")
    );
}

#[test]
fn rejects_missing_or_invalid_manifest_fields_at_the_metadata_seam() {
    let reader = PackageReader::new();
    let cases: &[(&[u8], ErrorPredicate)] = &[
        (br#"{}"#, |error| {
            matches!(error, PackageError::MissingString("name"))
        }),
        (br#"{"name":4}"#, |error| {
            matches!(error, PackageError::InvalidField { field: "name" })
        }),
        (br#"{"name":""}"#, |error| {
            matches!(error, PackageError::InvalidField { field: "name" })
        }),
        (br#"{"name":"x","version":1}"#, |error| {
            matches!(error, PackageError::InvalidField { field: "version" })
        }),
        (
            br#"{"name":"x","type":"browser"}"#,
            |error| matches!(error, PackageError::InvalidPackageType(value) if value == "browser"),
        ),
        (br#"{"name":"x","dependencies":[]}"#, |error| {
            matches!(
                error,
                PackageError::InvalidField {
                    field: "dependencies"
                }
            )
        }),
        (
            br#"{"name":"x","dependencies":{"dep":4}}"#,
            |error| matches!(error, PackageError::InvalidDependency { field: "dependencies", name } if name == "dep"),
        ),
        (
            br#"{"name":"x","peerDependenciesMeta":{"dep":{"optional":"yes"}}}"#,
            |error| {
                matches!(
                    error,
                    PackageError::InvalidField {
                        field: "peerDependenciesMeta"
                    }
                )
            },
        ),
        (
            br#"{"name":"x","exports":7}"#,
            |error| matches!(error, PackageError::InvalidExportTarget(location) if location == "."),
        ),
        (
            br#"{"name":"x","exports":{".":"./index.js","default":"./fallback.js"}}"#,
            |error| matches!(error, PackageError::MixedExportKeys),
        ),
    ];

    for (manifest, matches_expected) in cases {
        let error = reader
            .read(PackageSource::bytes(manifest))
            .expect_err("manifest must be rejected");
        assert!(matches_expected(&error), "unexpected error: {error:?}");
    }
}

#[test]
fn rejects_package_paths_that_escape_or_bypass_the_package_boundary() {
    let reader = PackageReader::new();
    let unsafe_exports = [
        "../outside.js",
        "./../outside.js",
        "./dir/../../outside.js",
        "/absolute.js",
        "./C:/windows.js",
        "./dir\\windows.js",
        "./node_modules/dep/index.js",
        "./%2e%2e/outside.js",
        "./dir%2foutside.js",
        "./dir%5coutside.js",
    ];
    for target in unsafe_exports {
        let manifest = serde_json::to_vec(&serde_json::json!({
            "name": "x",
            "exports": target,
        }))
        .expect("test manifest serialization");
        assert!(
            matches!(
                reader.read(PackageSource::bytes(&manifest)),
                Err(PackageError::InvalidPackagePath { .. })
            ),
            "unsafe target should fail: {target}"
        );
    }

    for target in ["../outside.js", "/absolute.js", "C:/windows.js"] {
        let manifest = serde_json::to_vec(&serde_json::json!({
            "name": "x",
            "main": target,
        }))
        .expect("test manifest serialization");
        assert!(
            matches!(
                reader.read(PackageSource::bytes(&manifest)),
                Err(PackageError::InvalidPackagePath { .. })
            ),
            "unsafe main should fail: {target}"
        );
    }
}

#[test]
fn keeps_manifest_identity_separate_from_package_content_identity() {
    let content =
        Sha256Digest::from_str("abababababababababababababababababababababababababababababababab")
            .expect("valid SHA-256");
    let compact = br#"{"name":"same","main":"index.js"}"#;
    let spaced = br#"{ "name": "same", "main": "index.js" }"#;
    let compact_package = PackageReader::new()
        .read(PackageSource::bytes(compact).with_content_identity(Some(content)))
        .expect("compact manifest");
    let spaced_package = PackageReader::new()
        .read(PackageSource::bytes(spaced).with_content_identity(Some(content)))
        .expect("spaced manifest");

    assert_eq!(compact_package.identity().content_sha256(), Some(content));
    assert_eq!(spaced_package.identity().content_sha256(), Some(content));
    assert_ne!(
        compact_package.identity().manifest_sha256(),
        spaced_package.identity().manifest_sha256()
    );
    assert_eq!(compact_package.name(), spaced_package.name());
    assert_eq!(compact_package.main_entry(), spaced_package.main_entry());
    assert!(Sha256Digest::from_str("not-a-digest").is_err());
}

#[test]
fn reports_the_manifest_read_stage() {
    let missing = fixture("does-not-exist.package.json");
    let error = PackageReader::new()
        .read(PackageSource::path(&missing))
        .expect_err("a missing manifest must fail at read");

    assert!(matches!(
        error,
        PackageError::ReadManifest { ref path, .. } if path == &missing
    ));
}
