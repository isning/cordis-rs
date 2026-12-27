//! Four-section contract suite for JavaScript `package.json` metadata freezing,
//! bounded no-follow manifest reading (`MAX_PACKAGE_MANIFEST_BYTES`), strict
//! lowercase `Sha256Digest`, and adversarial `PackagePath` boundary confinement.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use cordis_package::{
    ExportTarget, MAX_PACKAGE_MANIFEST_BYTES, PackageError, PackageKind, PackageReader,
    PackageSource, Sha256Digest,
};
use harness::{CountingAlloc, FdLeakGuard, SplitMix64};

// ============================================================================
// 1. Runner & Rig
// ============================================================================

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

fn build_padded_valid_manifest(total_bytes: usize) -> Vec<u8> {
    let prefix = br#"{"name":"padded-manifest","description":""#;
    let suffix = br#""}"#;
    assert!(total_bytes >= prefix.len() + suffix.len());
    let pad_len = total_bytes - prefix.len() - suffix.len();
    let mut out = Vec::with_capacity(total_bytes);
    out.extend_from_slice(prefix);
    out.resize(prefix.len() + pad_len, b'x');
    out.extend_from_slice(suffix);
    assert_eq!(out.len(), total_bytes);
    out
}

// ============================================================================
// 2. Positive Real-Fixture & Normalization Table
// ============================================================================

#[test]
fn unmodified_official_cordis_and_dsh_manifests_preserve_exact_identities() {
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
        package.main_entry().map(ToString::to_string).as_deref(),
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
    assert!(!package.dependencies()["@standard-schema/spec"].optional());
    assert!(package.peer_dependencies()["@cordisjs/fs"].optional());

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
    assert_eq!(cordis.exports().iter().len(), 0);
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
fn exports_normalization_digest_primitives_and_exact_size_ceiling_table() {
    let reader = PackageReader::new();
    let string = reader
        .read(PackageSource::bytes(
            br#"{"name":"plain","exports":"./index.js"}"#,
        ))
        .expect("string exports");
    let conditional = reader
        .read(PackageSource::bytes(
            br#"{"name":"conditions","exports":{"browser":"./browser.js","import":["./esm.js",null],"default":"./index.js"}}"#,
        ))
        .expect("conditional exports");
    let subpaths = reader
        .read(PackageSource::bytes(
            br#"{"name":"subpaths","exports":{".":"./index.js","./private":null,"./feature/*":"./feature/*.js"}}"#,
        ))
        .expect("subpath exports");
    let empty = reader
        .read(PackageSource::bytes(br#"{"name":"closed","exports":{}}"#))
        .expect("an empty exports map is valid");
    let entries = reader
        .read(PackageSource::bytes(
            br#"{"name":"entries","type":"commonjs","module":"dist/index.mjs","main":"./dist/index.cjs","peerDependencies":{"a":"1","b":"1"},"peerDependenciesMeta":{"a":{},"b":{"optional":false}}}"#,
        ))
        .expect("legacy package entries");

    assert!(matches!(
        string.exports().root(),
        Some(ExportTarget::Path(path)) if path.as_str() == "./index.js"
    ));
    assert_eq!(string.kind(), PackageKind::Unspecified);
    assert_eq!(string.version(), None);
    let ExportTarget::Conditions(conditions) = conditional.exports().root().expect("root") else {
        panic!("expected ordered conditions");
    };
    assert_eq!(
        conditions.iter().map(|c| c.name()).collect::<Vec<_>>(),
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
    assert!(!entries.peer_dependencies()["a"].optional());
    assert!(!entries.peer_dependencies()["b"].optional());

    // All 16 lower-hex digits round-trip through FromStr, as_bytes, to_hex_bytes, Display, Debug.
    let full_alphabet = "0123456789abcdeffedcba987654321000112233445566778899aabbccddeeff";
    let parsed = Sha256Digest::from_str(full_alphabet).expect("all 16 lowercase hex nibbles");
    assert_eq!(parsed.to_hex(), full_alphabet);
    assert_eq!(parsed.to_string(), full_alphabet);
    assert_eq!(
        std::str::from_utf8(&parsed.to_hex_bytes()).unwrap(),
        full_alphabet
    );
    assert_eq!(Sha256Digest::from_bytes(*parsed.as_bytes()), parsed);
    assert_eq!(
        format!("{parsed:?}"),
        format!("Sha256Digest(\"{full_alphabet}\")")
    );

    let compact = br#"{"name":"same","main":"index.js"}"#;
    let spaced = br#"{ "name": "same", "main": "index.js" }"#;
    let compact_pkg = reader
        .read(PackageSource::bytes(compact).with_content_identity(Some(parsed)))
        .unwrap();
    let spaced_pkg = reader
        .read(PackageSource::bytes(spaced).with_content_identity(Some(parsed)))
        .unwrap();
    assert_eq!(compact_pkg.identity().content_sha256(), Some(parsed));
    assert_eq!(spaced_pkg.identity().content_sha256(), Some(parsed));
    assert_ne!(
        compact_pkg.identity().manifest_sha256(),
        spaced_pkg.identity().manifest_sha256()
    );

    // Exact 1 MiB ceiling must succeed across both bytes and regular-file path inputs.
    assert_eq!(MAX_PACKAGE_MANIFEST_BYTES, 1_048_576);
    let exact_limit = build_padded_valid_manifest(1_048_576);
    let from_bytes = reader.read(PackageSource::bytes(&exact_limit)).unwrap();
    assert_eq!(from_bytes.name(), "padded-manifest");
    let tmp = tempfile::tempdir().unwrap();
    let exact_path = tmp.path().join("exact.package.json");
    std::fs::write(&exact_path, &exact_limit).unwrap();
    let from_path = reader.read(PackageSource::path(&exact_path)).unwrap();
    assert_eq!(
        from_path.identity().manifest_sha256(),
        from_bytes.identity().manifest_sha256()
    );
}

// ============================================================================
// 3. Boundary & Fail-Closed Table
// ============================================================================

struct DigestRejectCase {
    name: &'static str,
    input: &'static str,
}

const DIGEST_REJECT_CASES: &[DigestRejectCase] = &[
    DigestRejectCase {
        name: "empty",
        input: "",
    },
    DigestRejectCase {
        name: "len_63_short",
        input: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde",
    },
    DigestRejectCase {
        name: "len_65_long",
        input: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0",
    },
    DigestRejectCase {
        name: "uppercase_hi_nibble_a",
        input: "A123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    },
    DigestRejectCase {
        name: "uppercase_lo_nibble_f",
        input: "0F23456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    },
    DigestRejectCase {
        name: "ascii_below_zero_hi",
        input: "/123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    },
    DigestRejectCase {
        name: "ascii_above_nine_lo",
        input: "0:23456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    },
    DigestRejectCase {
        name: "ascii_below_lower_a_hi",
        input: "`123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    },
    DigestRejectCase {
        name: "ascii_above_lower_f_lo",
        input: "0g23456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    },
];

struct ManifestErrorCase {
    name: &'static str,
    manifest: &'static [u8],
    predicate: ErrorPredicate,
}

const MANIFEST_ERROR_CASES: &[ManifestErrorCase] = &[
    ManifestErrorCase {
        name: "malformed_json",
        manifest: br#"{"name":"unterminated"#,
        predicate: |e| matches!(e, PackageError::Json(_)),
    },
    ManifestErrorCase {
        name: "root_array_not_object",
        manifest: br#"[]"#,
        predicate: |e| matches!(e, PackageError::ManifestNotObject),
    },
    ManifestErrorCase {
        name: "missing_name",
        manifest: br#"{}"#,
        predicate: |e| matches!(e, PackageError::MissingString("name")),
    },
    ManifestErrorCase {
        name: "numeric_name",
        manifest: br#"{"name":4}"#,
        predicate: |e| matches!(e, PackageError::InvalidField { field: "name" }),
    },
    ManifestErrorCase {
        name: "empty_name",
        manifest: br#"{"name":""}"#,
        predicate: |e| matches!(e, PackageError::InvalidField { field: "name" }),
    },
    ManifestErrorCase {
        name: "numeric_version",
        manifest: br#"{"name":"x","version":1}"#,
        predicate: |e| matches!(e, PackageError::InvalidField { field: "version" }),
    },
    ManifestErrorCase {
        name: "empty_version",
        manifest: br#"{"name":"x","version":""}"#,
        predicate: |e| matches!(e, PackageError::InvalidField { field: "version" }),
    },
    ManifestErrorCase {
        name: "unsupported_package_type",
        manifest: br#"{"name":"x","type":"browser"}"#,
        predicate: |e| matches!(e, PackageError::InvalidPackageType(v) if v == "browser"),
    },
    ManifestErrorCase {
        name: "dependencies_array",
        manifest: br#"{"name":"x","dependencies":[]}"#,
        predicate: |e| {
            matches!(
                e,
                PackageError::InvalidField {
                    field: "dependencies"
                }
            )
        },
    },
    ManifestErrorCase {
        name: "dependency_non_string",
        manifest: br#"{"name":"x","dependencies":{"dep":4}}"#,
        predicate: |e| {
            matches!(
                e,
                PackageError::InvalidDependency {
                    field: "dependencies",
                    name
                } if name == "dep"
            )
        },
    },
    ManifestErrorCase {
        name: "dependency_empty_requirement",
        manifest: br#"{"name":"x","dependencies":{"dep":""}}"#,
        predicate: |e| {
            matches!(
                e,
                PackageError::InvalidDependency {
                    field: "dependencies",
                    name
                } if name == "dep"
            )
        },
    },
    ManifestErrorCase {
        name: "peer_meta_not_object",
        manifest: br#"{"name":"x","peerDependenciesMeta":[]}"#,
        predicate: |e| {
            matches!(
                e,
                PackageError::InvalidField {
                    field: "peerDependenciesMeta"
                }
            )
        },
    },
    ManifestErrorCase {
        name: "peer_meta_entry_not_object",
        manifest: br#"{"name":"x","peerDependenciesMeta":{"dep":true}}"#,
        predicate: |e| {
            matches!(
                e,
                PackageError::InvalidField {
                    field: "peerDependenciesMeta"
                }
            )
        },
    },
    ManifestErrorCase {
        name: "peer_meta_optional_not_bool",
        manifest: br#"{"name":"x","peerDependenciesMeta":{"dep":{"optional":"yes"}}}"#,
        predicate: |e| {
            matches!(
                e,
                PackageError::InvalidField {
                    field: "peerDependenciesMeta"
                }
            )
        },
    },
    ManifestErrorCase {
        name: "invalid_export_target_number",
        manifest: br#"{"name":"x","exports":7}"#,
        predicate: |e| matches!(e, PackageError::InvalidExportTarget(loc) if loc == "."),
    },
    ManifestErrorCase {
        name: "mixed_top_level_export_keys",
        manifest: br#"{"name":"x","exports":{".":"./index.js","default":"./fallback.js"}}"#,
        predicate: |e| matches!(e, PackageError::MixedExportKeys),
    },
    ManifestErrorCase {
        name: "mixed_nested_condition_subpath_keys",
        manifest: br#"{"name":"x","exports":{"import":{".":"./index.js"}}}"#,
        predicate: |e| matches!(e, PackageError::MixedExportKeys),
    },
];

#[test]
fn digest_manifest_shape_and_path_confinement_fail_closed_tables() {
    let mut failures = Vec::new();

    for case in DIGEST_REJECT_CASES {
        if !matches!(
            Sha256Digest::from_str(case.input),
            Err(PackageError::InvalidContentIdentity)
        ) {
            failures.push(format!(
                "DigestRejectCase [{}] unexpectedly accepted {:?}",
                case.name, case.input
            ));
        }
    }

    let reader = PackageReader::new();
    for case in MANIFEST_ERROR_CASES {
        match reader.read(PackageSource::bytes(case.manifest)) {
            Err(ref err) if (case.predicate)(err) => {}
            other => failures.push(format!(
                "ManifestErrorCase [{}] unexpected outcome: {other:?}",
                case.name
            )),
        }
    }

    let mut unsafe_exports: Vec<(String, String)> = [
        ("bare_dot", "."),
        ("bare_dot_dot", ".."),
        ("no_dot_slash_prefix", "index.js"),
        ("empty_after_dot_slash", "./"),
        ("duplicate_slash", "./dir//file.js"),
        ("inner_curdir", "././file.js"),
        ("parent_escape", "../outside.js"),
        ("dot_parent_escape", "./../outside.js"),
        ("deep_parent_escape", "./dir/../../outside.js"),
        ("absolute_root", "/absolute.js"),
        ("windows_drive_after_dot", "./C:/windows.js"),
        ("ntfs_ads_colon", "./dir/stream:hidden.js"),
        ("windows_backslash", "./dir\\windows.js"),
        ("lower_node_modules", "./node_modules/dep/index.js"),
        ("mixed_node_modules", "./Node_Modules/dep/index.js"),
        ("upper_node_modules", "./NODE_MODULES/dep/index.js"),
        ("pct_encoded_dot_lower", "./%2e%2e/outside.js"),
        ("pct_encoded_dot_upper", "./%2E%2E/outside.js"),
        ("pct_encoded_slash", "./dir%2foutside.js"),
        ("pct_encoded_backslash", "./dir%5coutside.js"),
        ("bidi_override", "./dir/\u{202E}evil.js"),
    ]
    .into_iter()
    .map(|(n, v)| (n.to_owned(), v.to_owned()))
    .collect();

    for ctrl in (0x00u8..=0x1Fu8).chain(std::iter::once(0x7Fu8)) {
        let ch = char::from(ctrl);
        unsafe_exports.push((
            format!("ascii_ctrl_0x{ctrl:02x}"),
            format!("./dir/bad{ch}file.js"),
        ));
    }

    for (label, target) in &unsafe_exports {
        let export_manifest = serde_json::to_vec(&serde_json::json!({
            "name": "x",
            "exports": target,
        }))
        .unwrap();
        if !matches!(
            reader.read(PackageSource::bytes(&export_manifest)),
            Err(PackageError::InvalidPackagePath { .. })
        ) {
            failures.push(format!("exports [{label}] accepted unsafe path {target:?}"));
        }

        if target != "." && target.starts_with('.') {
            let subpath_manifest = serde_json::to_vec(&serde_json::json!({
                "name": "x",
                "exports": { target: "./ok.js" },
            }))
            .unwrap();
            if !matches!(
                reader.read(PackageSource::bytes(&subpath_manifest)),
                Err(PackageError::InvalidPackagePath { .. })
            ) {
                failures.push(format!(
                    "exports subpath [{label}] accepted unsafe key {target:?}"
                ));
            }
        } else if !target.starts_with('.') {
            let mixed_manifest = serde_json::to_vec(&serde_json::json!({
                "name": "x",
                "exports": { ".": "./ok.js", target: "./ok.js" },
            }))
            .unwrap();
            if !matches!(
                reader.read(PackageSource::bytes(&mixed_manifest)),
                Err(PackageError::MixedExportKeys)
            ) {
                failures.push(format!(
                    "exports mixed key [{label}] did not reject non-dot key {target:?}"
                ));
            }
        }
    }

    for legacy_bad in [
        "../outside.js",
        "/absolute.js",
        "C:/windows.js",
        "dir/ads:stream.js",
        "dir\\win.js",
        "Node_Modules/dep/index.js",
        "dir/\x07ctrl.js",
        "dir/\u{202E}bidi.js",
    ] {
        for field in ["main", "module"] {
            let manifest = serde_json::to_vec(&serde_json::json!({
                "name": "x",
                field: legacy_bad,
            }))
            .unwrap();
            if !matches!(
                reader.read(PackageSource::bytes(&manifest)),
                Err(PackageError::InvalidPackagePath { .. })
            ) {
                failures.push(format!(
                    "{field} accepted unsafe legacy path {legacy_bad:?}"
                ));
            }
        }
    }

    // Dynamic TempDir filesystem confinement checks: missing, directory, symlink, and 1 MiB + 1.
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist.package.json");
    if !matches!(
        reader.read(PackageSource::path(&missing)),
        Err(PackageError::ReadManifest { ref path, .. }) if path == &missing
    ) {
        failures.push("missing manifest path did not report ReadManifest".to_owned());
    }

    if !matches!(
        reader.read(PackageSource::path(tmp.path())),
        Err(PackageError::ReadManifest { ref path, .. }) if path == tmp.path()
    ) {
        failures.push("directory manifest path did not fail closed with ReadManifest".to_owned());
    }

    #[cfg(unix)]
    {
        let real = tmp.path().join("real.package.json");
        std::fs::write(&real, br#"{"name":"real"}"#).unwrap();
        let sym = tmp.path().join("symlink.package.json");
        std::os::unix::fs::symlink(&real, &sym).unwrap();
        if !matches!(
            reader.read(PackageSource::path(&sym)),
            Err(PackageError::ReadManifest { ref path, .. }) if path == &sym
        ) {
            failures.push("symlink manifest path was not rejected under NoFollow".to_owned());
        }
    }

    let oversized = build_padded_valid_manifest((MAX_PACKAGE_MANIFEST_BYTES as usize) + 1);
    if !matches!(
        reader.read(PackageSource::bytes(&oversized)),
        Err(PackageError::ManifestTooLarge { max_bytes }) if max_bytes == MAX_PACKAGE_MANIFEST_BYTES
    ) {
        failures.push("1 MiB + 1 byte slice did not fail closed with ManifestTooLarge".to_owned());
    }
    let oversized_path = tmp.path().join("oversized.package.json");
    std::fs::write(&oversized_path, &oversized).unwrap();
    if !matches!(
        reader.read(PackageSource::path(&oversized_path)),
        Err(PackageError::ManifestTooLarge { max_bytes }) if max_bytes == MAX_PACKAGE_MANIFEST_BYTES
    ) {
        failures.push("1 MiB + 1 file did not fail closed with ManifestTooLarge".to_owned());
    }

    assert!(
        failures.is_empty(),
        "Package metadata fail-closed table failures:\n{}",
        failures.join("\n")
    );
}

// ============================================================================
// 4. CountingAlloc Zero-Alloc Digest, FdLeakGuard & SplitMix64 Corpus Probes
// ============================================================================

#[test]
fn sha256_digest_stack_formatting_zero_alloc_and_fd_leak_guard_hold() {
    let hex_str = "da3939f1925372b6258726f5041c241a38413e39baffa5b852dc207e7d83cd29";
    let digest = CountingAlloc::assert_zero_allocs("Sha256Digest::from_str", || {
        Sha256Digest::from_str(hex_str).unwrap()
    });
    let hex_bytes =
        CountingAlloc::assert_zero_allocs("Sha256Digest::to_hex_bytes", || digest.to_hex_bytes());
    assert_eq!(std::str::from_utf8(&hex_bytes).unwrap(), hex_str);

    let mut preallocated = String::with_capacity(128);
    CountingAlloc::assert_zero_allocs("Sha256Digest Display + Debug into warm buffer", || {
        write!(&mut preallocated, "{digest}").unwrap();
        preallocated.clear();
        write!(&mut preallocated, "{digest:?}").unwrap();
    });

    let tmp = tempfile::tempdir().unwrap();
    let ok_path = tmp.path().join("ok.package.json");
    std::fs::write(&ok_path, br#"{"name":"fd-probe","exports":"./index.mjs"}"#).unwrap();
    let reader = PackageReader::new();
    let fd_guard = FdLeakGuard::capture("PackageReader::read bounded file loop");
    for _ in 0..32 {
        assert_eq!(
            reader.read(PackageSource::path(&ok_path)).unwrap().name(),
            "fd-probe"
        );
        assert!(reader.read(PackageSource::path(tmp.path())).is_err());
    }
    fd_guard.verify_zero_delta();

    let mut rng = SplitMix64::new(0x504B_475F_5041_5448);
    let bad_tokens = [
        ":",
        "\\",
        "\0",
        "\x1f",
        "\u{202E}",
        "/../",
        "/Node_Modules/",
    ];
    for round in 0..48 {
        let tok = *rng.choose(&bad_tokens);
        let candidate = format!("./seg-{round}{tok}leaf.mjs");
        let manifest = serde_json::to_vec(&serde_json::json!({
            "name": "corpus",
            "exports": candidate,
        }))
        .unwrap();
        assert!(
            matches!(
                reader.read(PackageSource::bytes(&manifest)),
                Err(PackageError::InvalidPackagePath { .. })
            ),
            "SplitMix64 round {round} failed to reject {candidate:?}"
        );
    }
}
