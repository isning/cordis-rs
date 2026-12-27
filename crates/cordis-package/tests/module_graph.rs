//! Four-section contract suite for deterministic ESM module-graph preparation,
//! single-allocator traversal stability, bare `.`/`..` and case-insensitive
//! `node_modules` confinement, dynamic `TempDir` symlink escape rejection, and
//! `MAX_MODULE_SOURCE_BYTES` (`16 MiB`) bounded source reading.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::borrow::Borrow;
use std::path::{Path, PathBuf};

use cordis_package::{
    MAX_MODULE_SOURCE_BYTES, ModuleEdgeKind, ModuleGraphBuilder, ModuleGraphError,
    ModuleGraphPhase, ModuleGraphTerminalState, ModuleId, ModuleTarget, PackageReader,
    PackageSource, PreparedPackage,
};
use harness::{FdLeakGuard, SplitMix64};

// ============================================================================
// 1. Runner & Rig
// ============================================================================

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/official-js-compat")
}

fn cordis_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/official-cordis-core")
}

fn adversarial_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/adversarial-js")
}

fn parse_manifest(bytes: &[u8]) -> PreparedPackage {
    PackageReader::new()
        .read(PackageSource::bytes(bytes))
        .expect("test manifest valid")
}

// ============================================================================
// 2. Positive Official-Oracle, Export Selection & Exact Ceiling Table
// ============================================================================

#[test]
fn prepares_unchanged_official_oracle_cycles_dynamic_imports_and_export_branches() {
    let root = fixture_root();
    let package = PackageReader::new()
        .read(PackageSource::path(&root.join("package.json")))
        .expect("the unchanged official fixture manifest parses");
    let graph = ModuleGraphBuilder::new()
        .build_from_entry(&package, &root, "./scenarios/modules.mjs")
        .expect("the unchanged official fixture graph prepares");

    assert_eq!(graph.package_name(), "@r5/cordis-exact-fixtures");
    assert_eq!(
        graph.manifest_sha256(),
        package.identity().manifest_sha256()
    );
    assert_eq!(graph.entry().as_str(), "./scenarios/modules.mjs");
    let entry_borrowed: &str = Borrow::borrow(graph.entry());
    assert_eq!(entry_borrowed, "./scenarios/modules.mjs");
    assert_eq!(
        graph.modules().len(),
        5,
        "cycles and duplicate imports reuse one node"
    );

    let scenario = graph.module("./scenarios/modules.mjs").unwrap();
    assert_eq!(scenario.id().as_str(), "./scenarios/modules.mjs");
    assert_eq!(
        scenario.source_sha256().to_string(),
        "a0a636a2b58d17274990fe9901ec29a4b8f401fb44259f109e5565d742ce280a"
    );
    assert_eq!(
        scenario.source(),
        include_bytes!("fixtures/official-js-compat/scenarios/modules.mjs")
    );
    assert!(scenario.edges().iter().any(|edge| {
        edge.kind() == ModuleEdgeKind::Dynamic
            && edge.specifier() == "../modules/singleton.mjs"
            && matches!(edge.target(), ModuleTarget::Internal(id) if id.as_str() == "./modules/singleton.mjs")
    }));

    let cycle_a = graph.module("./modules/cycle-a.mjs").unwrap();
    let cycle_b = graph.module("./modules/cycle-b.mjs").unwrap();
    assert!(cycle_a.edges().iter().any(|edge| {
        matches!(edge.target(), ModuleTarget::Internal(id) if id.as_str() == "./modules/cycle-b.mjs")
    }));
    assert!(cycle_b.edges().iter().any(|edge| {
        matches!(edge.target(), ModuleTarget::Internal(id) if id.as_str() == "./modules/cycle-a.mjs")
    }));

    let tla = graph.module("./modules/tla.mjs").unwrap();
    assert_eq!(
        tla.source_sha256().to_string(),
        "7f7e6f387feeb00c18569cd7d0d078da2fa9db79aa4f4862a568b78e32bebdee"
    );
    assert_eq!(
        tla.source(),
        include_bytes!("fixtures/official-js-compat/modules/tla.mjs")
    );
    assert_eq!(
        graph.graph_sha256().to_string(),
        "b2672ac14b1ede922a517228a5c990d21cdf71af1bedde7cf72ac0989ef232a0"
    );

    // Exact export selection and retained external edges on official-cordis-core.
    let c_root = cordis_root();
    let c_pkg = PackageReader::new()
        .read(PackageSource::path(&c_root.join("package.json")))
        .unwrap();
    let default_builder: ModuleGraphBuilder = Default::default();
    let c_graph = default_builder
        .build_package_subpath(&c_pkg, &c_root, ".", ["import"])
        .unwrap();
    assert_eq!(c_graph.entry().as_str(), "./lib/index.js");
    let c_mod = c_graph.module("./lib/index.js").unwrap();
    assert_eq!(
        c_mod.source_sha256().to_string(),
        "c09e3471a0d5381d4dd2f540cd1f7b95f7cee4b72dea593e9dc28acd4ded0811"
    );
    assert_eq!(c_mod.edges().len(), 7);
    assert!(c_mod.edges().iter().all(|edge| {
        edge.kind() == ModuleEdgeKind::Static
            && edge.specifier() == "cosmokit"
            && matches!(edge.target(), ModuleTarget::External(name) if name == "cosmokit")
    }));

    // Export-from, export-star, nested fallback, alternatives, legacy module/main, import.meta, and type-only imports.
    let adv_root = adversarial_root();
    let adv_pkg = PackageReader::new()
        .read(PackageSource::path(&adv_root.join("package.json")))
        .unwrap();
    let exp_graph = ModuleGraphBuilder::new()
        .build_from_entry(&adv_pkg, &adv_root, "./exports.mjs")
        .unwrap();
    assert_eq!(exp_graph.modules().len(), 2);
    assert_eq!(exp_graph.module("./exports.mjs").unwrap().edges().len(), 2);

    let nested = parse_manifest(
        br#"{"name":"nested","type":"module","exports":{".":{"import":{"browser":"./missing.mjs"},"default":[{"node":"./missing.mjs"},"./exported.mjs"]}}}"#,
    );
    let nested_graph = ModuleGraphBuilder::new()
        .build_package_subpath(&nested, &adv_root, ".", ["import"])
        .unwrap();
    assert_eq!(nested_graph.entry().as_str(), "./exported.mjs");

    let legacy_module =
        parse_manifest(br#"{"name":"legacy-mod","type":"module","module":"./exported.mjs","main":"./missing.mjs"}"#);
    assert_eq!(
        ModuleGraphBuilder::new()
            .build_package_subpath(&legacy_module, &adv_root, ".", ["import"])
            .unwrap()
            .entry()
            .as_str(),
        "./exported.mjs"
    );

    let legacy_main = parse_manifest(br#"{"name":"legacy-main","main":"./exported.mjs"}"#);
    assert_eq!(
        ModuleGraphBuilder::new()
            .build_package_subpath(&legacy_main, &adv_root, ".", ["import"])
            .unwrap()
            .entry()
            .as_str(),
        "./exported.mjs"
    );

    // Dynamic TempDir check for TypeScript `import type`, `import.meta.url`, `.js` under `type: "module"`, and exact 16 MiB source ceiling.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("entry.ts"),
        b"import type { Ghost } from './does-not-exist.ts';\nimport './peer.js';\nexport const u = import.meta.url;\n",
    )
    .unwrap();
    let exact_16m_prefix = b"export const ok = 1;\n// ";
    assert_eq!(MAX_MODULE_SOURCE_BYTES, 16_777_216);
    let mut exact_16m = Vec::with_capacity(16_777_216);
    exact_16m.extend_from_slice(exact_16m_prefix);
    exact_16m.resize(16_777_216 - 1, b'a');
    exact_16m.push(b'\n');
    std::fs::write(tmp.path().join("peer.js"), &exact_16m).unwrap();

    let ts_pkg =
        parse_manifest(br#"{"name":"ts-exact-16m","type":"module","exports":"./entry.ts"}"#);
    let ts_graph = ModuleGraphBuilder::new()
        .build_package_subpath(&ts_pkg, tmp.path(), ".", ["import"])
        .expect("type-only import skipped, import.meta skipped, and exact 16 MiB module accepted");
    assert_eq!(ts_graph.modules().len(), 2);
    let ts_edges = ts_graph.module("./entry.ts").unwrap().edges();
    assert_eq!(ts_edges.len(), 1);
    assert_eq!(ts_edges[0].specifier(), "./peer.js");
}

// ============================================================================
// 3. Boundary & Fail-Closed ImportConfinementCase Table
// ============================================================================

struct ImportConfinementCase {
    name: &'static str,
    importer_rel: &'static str,
    specifier: &'static str,
    expected_phase: ModuleGraphPhase,
    expected_substr: &'static str,
}

const IMPORT_CONFINEMENT_CASES: &[ImportConfinementCase] = &[
    ImportConfinementCase {
        name: "bare_dot_at_root",
        importer_rel: "entry.mjs",
        specifier: ".",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "not a file contained by the package root",
    },
    ImportConfinementCase {
        name: "bare_dot_in_subdir",
        importer_rel: "sub/entry.mjs",
        specifier: ".",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "not a file contained by the package root",
    },
    ImportConfinementCase {
        name: "bare_dot_dot_escaping_root",
        importer_rel: "entry.mjs",
        specifier: "..",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "not a file contained by the package root",
    },
    ImportConfinementCase {
        name: "bare_dot_dot_resolving_to_root_dir",
        importer_rel: "sub/entry.mjs",
        specifier: "..",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "not a file contained by the package root",
    },
    ImportConfinementCase {
        name: "dot_slash_dot_dot_escaping_root",
        importer_rel: "entry.mjs",
        specifier: "./..",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "not a file contained by the package root",
    },
    ImportConfinementCase {
        name: "parent_file_outside_package_root",
        importer_rel: "entry.mjs",
        specifier: "../outside.mjs",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "not a file contained by the package root",
    },
    ImportConfinementCase {
        name: "subdir_directory_target",
        importer_rel: "entry.mjs",
        specifier: "./sub",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "not a file contained by the package root",
    },
    ImportConfinementCase {
        name: "mixed_case_node_modules_direct",
        importer_rel: "entry.mjs",
        specifier: "./Node_Modules/dep/index.mjs",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "nested dependencies",
    },
    ImportConfinementCase {
        name: "upper_case_node_modules_direct",
        importer_rel: "entry.mjs",
        specifier: "./NODE_MODULES/dep/index.mjs",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "nested dependencies",
    },
    ImportConfinementCase {
        name: "query_string_specifier",
        importer_rel: "entry.mjs",
        specifier: "./leaf.mjs?version=1",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "query and fragment",
    },
    ImportConfinementCase {
        name: "fragment_specifier",
        importer_rel: "entry.mjs",
        specifier: "./leaf.mjs#section",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "query and fragment",
    },
    ImportConfinementCase {
        name: "colon_in_relative_specifier",
        importer_rel: "entry.mjs",
        specifier: "./ads:hidden.mjs",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "unsafe path or control",
    },
    ImportConfinementCase {
        name: "backslash_in_relative_specifier",
        importer_rel: "entry.mjs",
        specifier: "./sub\\leaf.mjs",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "unsafe path or control",
    },
    ImportConfinementCase {
        name: "ascii_control_in_relative_specifier",
        importer_rel: "entry.mjs",
        specifier: "./sub/\x07leaf.mjs",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "unsafe path or control",
    },
    ImportConfinementCase {
        name: "bidi_override_in_relative_specifier",
        importer_rel: "entry.mjs",
        specifier: "./sub/\u{202E}leaf.mjs",
        expected_phase: ModuleGraphPhase::ResolveImport,
        expected_substr: "unsafe path or control",
    },
];

#[test]
fn module_graph_confinement_symlinks_caps_and_phase_fail_closed_tables() {
    let mut failures = Vec::new();
    let builder = ModuleGraphBuilder::new();

    // 1. Static adversarial regular-file fixtures.
    let adv_root = adversarial_root();
    let adv_pkg = PackageReader::new()
        .read(PackageSource::path(&adv_root.join("package.json")))
        .unwrap();

    for (entry, expected_phase) in [
        ("./nonliteral.mjs", ModuleGraphPhase::AnalyzeModule),
        ("./missing.mjs", ModuleGraphPhase::ResolveImport),
        ("./invalid.mjs", ModuleGraphPhase::ParseModule),
        ("./common.cjs", ModuleGraphPhase::ParseModule),
        ("invalid-unprefixed.mjs", ModuleGraphPhase::ResolveEntry),
    ] {
        match builder.build_from_entry(&adv_pkg, &adv_root, entry) {
            Err(err)
                if err.phase() == expected_phase
                    && err.terminal_state() == ModuleGraphTerminalState::Failed => {}
            other => failures.push(format!(
                "adversarial [{entry}] expected phase {expected_phase:?}, got {other:?}"
            )),
        }
    }

    // 2. Dynamic TempDir sandbox for ImportConfinementCase + symlink escapes + 16 MiB + 1 + UTF-8/script/unknown ext.
    let outer = tempfile::tempdir().unwrap();
    let outside_file = outer.path().join("outside.mjs");
    std::fs::write(&outside_file, b"export const secret = 42;\n").unwrap();
    let pkg_root = outer.path().join("pkg");
    std::fs::create_dir_all(pkg_root.join("sub")).unwrap();
    std::fs::create_dir_all(pkg_root.join("Node_Modules/dep")).unwrap();
    std::fs::write(
        pkg_root.join("Node_Modules/dep/index.mjs"),
        b"export const nested = 1;\n",
    )
    .unwrap();
    std::fs::write(pkg_root.join("leaf.mjs"), b"export const leaf = 1;\n").unwrap();

    let sandbox_pkg = parse_manifest(br#"{"name":"sandbox-pkg","type":"module"}"#);

    for case in IMPORT_CONFINEMENT_CASES {
        let importer_path = pkg_root.join(case.importer_rel);
        let escaped = serde_json::to_string(case.specifier).unwrap();
        std::fs::write(&importer_path, format!("import {escaped};\n")).unwrap();
        let entry_arg = format!("./{}", case.importer_rel);
        match builder.build_from_entry(&sandbox_pkg, &pkg_root, &entry_arg) {
            Err(err)
                if err.phase() == case.expected_phase
                    && err.terminal_state() == ModuleGraphTerminalState::Failed
                    && err.to_string().contains(case.expected_substr) => {}
            other => failures.push(format!(
                "ImportConfinementCase [{}] ({:?}) unexpected: {other:?}",
                case.name, case.specifier
            )),
        }
    }

    // Dynamic symlink entry escape (`./escape.mjs -> ../outside.mjs`), symlink import escape,
    // symlink into mixed-case `Node_Modules`, non-UTF-8 canonical target, and unreadable file Io error.
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let sym_entry = pkg_root.join("escape.mjs");
        symlink(&outside_file, &sym_entry).unwrap();
        match builder.build_from_entry(&sandbox_pkg, &pkg_root, "./escape.mjs") {
            Err(err) if err.phase() == ModuleGraphPhase::ResolveEntry => {}
            other => failures.push(format!(
                "dynamic symlink entry escape unexpected: {other:?}"
            )),
        }

        std::fs::write(
            pkg_root.join("import-escape.mjs"),
            b"import './escape.mjs';\n",
        )
        .unwrap();
        match builder.build_from_entry(&sandbox_pkg, &pkg_root, "./import-escape.mjs") {
            Err(err) if err.phase() == ModuleGraphPhase::ResolveImport => {}
            other => failures.push(format!(
                "dynamic symlink import escape unexpected: {other:?}"
            )),
        }

        let sym_nm = pkg_root.join("sneaky-nm.mjs");
        symlink(pkg_root.join("Node_Modules/dep/index.mjs"), &sym_nm).unwrap();
        std::fs::write(
            pkg_root.join("import-sneaky-nm.mjs"),
            b"import './sneaky-nm.mjs';\n",
        )
        .unwrap();
        match builder.build_from_entry(&sandbox_pkg, &pkg_root, "./import-sneaky-nm.mjs") {
            Err(err)
                if err.phase() == ModuleGraphPhase::ResolveImport
                    && err.to_string().contains("nested dependencies") => {}
            other => failures.push(format!(
                "symlink into mixed-case Node_Modules unexpected: {other:?}"
            )),
        }

        let bad_utf8_target = pkg_root.join(OsStr::from_bytes(b"non_utf8_\xff.mjs"));
        std::fs::write(&bad_utf8_target, b"export const x = 1;\n").unwrap();
        let sym_bad_utf8 = pkg_root.join("link-bad-utf8.mjs");
        symlink(&bad_utf8_target, &sym_bad_utf8).unwrap();
        std::fs::write(
            pkg_root.join("import-bad-utf8.mjs"),
            b"import './link-bad-utf8.mjs';\n",
        )
        .unwrap();
        match builder.build_from_entry(&sandbox_pkg, &pkg_root, "./import-bad-utf8.mjs") {
            Err(err)
                if err.phase() == ModuleGraphPhase::ResolveImport
                    && err.to_string().contains("not valid UTF-8") => {}
            other => failures.push(format!("non-UTF-8 canonical target unexpected: {other:?}")),
        }

        // Unreadable regular file triggers `BoundedReadError::Io` inside `read_module_source`.
        let unreadable = pkg_root.join("unreadable.mjs");
        std::fs::write(&unreadable, b"export const x = 1;\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let enforces_unreadable = std::fs::File::open(&unreadable).is_err();
        let unreadable_res = builder.build_from_entry(&sandbox_pkg, &pkg_root, "./unreadable.mjs");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
        if enforces_unreadable
            && !matches!(unreadable_res, Err(ref e) if e.phase() == ModuleGraphPhase::ReadSource)
        {
            failures.push(format!(
                "unreadable source file expected ReadSource, got {unreadable_res:?}"
            ));
        }
    }

    // Invalid UTF-8 source bytes, `.js` script in CommonJS package, unknown file extension, and 16 MiB + 1 source cap.
    std::fs::write(pkg_root.join("bad-bytes.mjs"), b"export const x = \xff;\n").unwrap();
    if !matches!(
        builder.build_from_entry(&sandbox_pkg, &pkg_root, "./bad-bytes.mjs"),
        Err(ModuleGraphError::InvalidUtf8 { ref module }) if module == "./bad-bytes.mjs"
    ) {
        failures.push("invalid UTF-8 source bytes did not return InvalidUtf8".to_owned());
    }

    std::fs::write(pkg_root.join("script.js"), b"const x = 1;\n").unwrap();
    let cjs_pkg = parse_manifest(br#"{"name":"cjs-pkg","type":"commonjs"}"#);
    if !matches!(
        builder.build_from_entry(&cjs_pkg, &pkg_root, "./script.js"),
        Err(ModuleGraphError::UnsupportedScriptModule { .. })
    ) {
        failures.push("CommonJS .js file did not return UnsupportedScriptModule".to_owned());
    }

    std::fs::write(pkg_root.join("unknown.txt"), b"export const x = 1;\n").unwrap();
    if !matches!(
        builder.build_from_entry(&sandbox_pkg, &pkg_root, "./unknown.txt"),
        Err(ModuleGraphError::ParseModule { .. })
    ) {
        failures.push("unknown extension .txt did not fail closed at ParseModule".to_owned());
    }

    let over_16m = vec![b' '; (MAX_MODULE_SOURCE_BYTES as usize) + 1];
    std::fs::write(pkg_root.join("huge.mjs"), &over_16m).unwrap();
    match builder.build_from_entry(&sandbox_pkg, &pkg_root, "./huge.mjs") {
        Err(err) if err.phase() == ModuleGraphPhase::ReadSource => {}
        other => failures.push(format!(
            "16 MiB + 1 module expected ReadSource, got {other:?}"
        )),
    }

    // Missing package_root and export selection failure branches.
    if !matches!(
        builder.build_from_entry(&sandbox_pkg, outer.path().join("missing-root"), "./leaf.mjs"),
        Err(ref e) if e.phase() == ModuleGraphPhase::ResolveEntry
    ) {
        failures.push("missing package_root did not fail at ResolveEntry".to_owned());
    }

    let blocked =
        parse_manifest(br#"{"name":"blocked","exports":{"import":[null],"default":"./leaf.mjs"}}"#);
    if !matches!(
        builder.build_package_subpath(&blocked, &pkg_root, ".", ["import"]),
        Err(ref e) if e.phase() == ModuleGraphPhase::ResolveEntry
    ) {
        failures.push("blocked alternative array did not fail closed".to_owned());
    }

    let alt_nomatch =
        parse_manifest(br#"{"name":"alt-nomatch","exports":{".":[{"browser":"./leaf.mjs"}]}}"#);
    if !matches!(
        builder.build_package_subpath(&alt_nomatch, &pkg_root, ".", ["import"]),
        Err(ref e) if e.phase() == ModuleGraphPhase::ResolveEntry
    ) {
        failures.push("unmatched alternative array did not fail closed".to_owned());
    }

    if !matches!(
        builder.build_package_subpath(&alt_nomatch, &pkg_root, "./missing-subpath", ["import"]),
        Err(ref e) if e.phase() == ModuleGraphPhase::ResolveEntry
            && e.to_string().contains("does not export this exact subpath")
    ) {
        failures.push("missing exact subpath without wildcard diagnostic mismatch".to_owned());
    }

    let cordis_r = cordis_root();
    let cordis_p = PackageReader::new()
        .read(PackageSource::path(&cordis_r.join("package.json")))
        .unwrap();
    if !matches!(
        builder.build_package_subpath(&cordis_p, &cordis_r, "./src/context", ["import"]),
        Err(ref e) if e.phase() == ModuleGraphPhase::ResolveEntry
            && e.to_string().contains("subpath pattern matching")
    ) {
        failures.push("wildcard subpath diagnostic mismatch".to_owned());
    }

    if !matches!(
        builder.build_package_subpath(&sandbox_pkg, &pkg_root, ".", ["import"]),
        Err(ref e) if e.phase() == ModuleGraphPhase::ResolveEntry
            && e.to_string().contains("no exports, module, or main")
    ) {
        failures.push("entryless package diagnostic mismatch".to_owned());
    }

    let legacy_only = parse_manifest(br#"{"name":"legacy","main":"./leaf.mjs"}"#);
    if !matches!(
        builder.build_package_subpath(&legacy_only, &pkg_root, "./sub", ["import"]),
        Err(ref e) if e.phase() == ModuleGraphPhase::ResolveEntry
            && e.to_string().contains("only for the package root")
    ) {
        failures.push("legacy non-root subpath diagnostic mismatch".to_owned());
    }

    assert!(
        failures.is_empty(),
        "Module graph confinement table failures:\n{}",
        failures.join("\n")
    );
}

// ============================================================================
// 4. Single-Allocator Cyclic Graph Determinism, FdLeakGuard & Perturbation Probes
// ============================================================================

#[test]
fn cyclic_graph_reuses_single_allocator_deterministically_with_zero_fd_leak() {
    let root = fixture_root();
    let package = PackageReader::new()
        .read(PackageSource::path(&root.join("package.json")))
        .unwrap();
    let builder = ModuleGraphBuilder::new();
    let baseline = builder
        .build_from_entry(&package, &root, "./scenarios/modules.mjs")
        .unwrap();

    let fd_guard = FdLeakGuard::capture("ModuleGraphBuilder cyclic single-allocator loop");
    for _ in 0..16 {
        let again = builder
            .build_from_entry(&package, &root, "./scenarios/modules.mjs")
            .unwrap();
        assert_eq!(again.graph_sha256(), baseline.graph_sha256());
        assert_eq!(again.modules(), baseline.modules());
    }
    fd_guard.verify_zero_delta();

    // Verify graph_sha256 sensitivity to package name, manifest bytes, entry, edge kind, and source bytes.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("a.mjs"),
        b"import './b.mjs';\nimport 'ext-pkg';\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("b.mjs"), b"import './a.mjs';\n").unwrap();

    let pkg_v1 = parse_manifest(br#"{"name":"cycle-pkg","type":"module"}"#);
    let pkg_v2 = parse_manifest(br#"{"name":"cycle-pkg-renamed","type":"module"}"#);
    let pkg_spaced = parse_manifest(br#"{ "name": "cycle-pkg", "type": "module" }"#);

    let g_base = builder
        .build_from_entry(&pkg_v1, tmp.path(), "./a.mjs")
        .unwrap();
    let g_renamed = builder
        .build_from_entry(&pkg_v2, tmp.path(), "./a.mjs")
        .unwrap();
    let g_spaced = builder
        .build_from_entry(&pkg_spaced, tmp.path(), "./a.mjs")
        .unwrap();
    let g_entry_b = builder
        .build_from_entry(&pkg_v1, tmp.path(), "./b.mjs")
        .unwrap();

    std::fs::write(
        tmp.path().join("a.mjs"),
        b"const load = () => import('./b.mjs');\nimport 'ext-pkg';\n",
    )
    .unwrap();
    let g_dynamic = builder
        .build_from_entry(&pkg_v1, tmp.path(), "./a.mjs")
        .unwrap();

    let digests = [
        g_base.graph_sha256(),
        g_renamed.graph_sha256(),
        g_spaced.graph_sha256(),
        g_entry_b.graph_sha256(),
        g_dynamic.graph_sha256(),
    ];
    for i in 0..digests.len() {
        for j in (i + 1)..digests.len() {
            assert_ne!(
                digests[i], digests[j],
                "graph digest pair ({i}, {j}) collided"
            );
        }
    }

    let mut rng = SplitMix64::new(0x4752_4150_485F_5345);
    let mut prev_digest = g_dynamic.graph_sha256();
    for step in 0..16 {
        let nonce = rng.next_u64();
        std::fs::write(
            tmp.path().join("b.mjs"),
            format!("import './a.mjs';\nexport const n = {nonce};\n"),
        )
        .unwrap();
        let next_g = builder
            .build_from_entry(&pkg_v1, tmp.path(), "./a.mjs")
            .unwrap();
        assert_ne!(
            next_g.graph_sha256(),
            prev_digest,
            "SplitMix64 step {step} failed to perturb graph_sha256"
        );
        prev_digest = next_g.graph_sha256();
    }
    let _: Option<&cordis_package::PreparedModule> =
        g_base.module(ModuleId::as_str(g_base.entry()));
}
