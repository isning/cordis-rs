//! Public module-graph behavior against the unchanged official oracle fixture.

use std::path::{Path, PathBuf};

use cordis_package::{
    ModuleEdgeKind, ModuleGraphBuilder, ModuleGraphError, ModuleGraphPhase,
    ModuleGraphTerminalState, ModuleTarget, PackageReader, PackageSource,
};

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/official-js-compat")
}

fn cordis_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/official-cordis-core")
}

fn adversarial_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/adversarial-js")
}

#[test]
fn prepares_unchanged_cycle_dynamic_and_tla_sources_once() {
    let root = fixture_root();
    let package = PackageReader::new()
        .read(PackageSource::path(&root.join("package.json")))
        .expect("the unchanged official fixture manifest parses");
    let graph = ModuleGraphBuilder::new()
        .build_from_entry(&package, &root, "./scenarios/modules.mjs")
        .expect("the unchanged official fixture graph prepares");

    assert_eq!(graph.package_name(), "@r5/cordis-exact-fixtures");
    assert_eq!(graph.entry().as_str(), "./scenarios/modules.mjs");
    assert_eq!(
        graph.modules().len(),
        5,
        "cycles and duplicate imports reuse one node"
    );

    let scenario = graph.module("./scenarios/modules.mjs").unwrap();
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

    let second = ModuleGraphBuilder::new()
        .build_from_entry(&package, &root, "./scenarios/modules.mjs")
        .unwrap();
    assert_eq!(graph.graph_sha256(), second.graph_sha256());
    assert_eq!(
        graph.graph_sha256().to_string(),
        "b2672ac14b1ede922a517228a5c990d21cdf71af1bedde7cf72ac0989ef232a0"
    );
    assert_eq!(graph.modules(), second.modules());
}

#[test]
fn selects_the_existing_exact_export_and_preserves_external_edges() {
    let root = cordis_root();
    let package = PackageReader::new()
        .read(PackageSource::path(&root.join("package.json")))
        .expect("the unchanged Cordis manifest parses");
    let graph = ModuleGraphBuilder::new()
        .build_package_subpath(&package, &root, ".", ["import"])
        .expect("the default JavaScript export resolves without a wrapper");

    assert_eq!(graph.entry().as_str(), "./lib/index.js");
    assert_eq!(graph.modules().len(), 1);
    let module = graph.module("./lib/index.js").unwrap();
    assert_eq!(
        module.source_sha256().to_string(),
        "c09e3471a0d5381d4dd2f540cd1f7b95f7cee4b72dea593e9dc28acd4ded0811"
    );
    assert_eq!(module.edges().len(), 7);
    assert!(module.edges().iter().all(|edge| {
        edge.kind() == ModuleEdgeKind::Static
            && edge.specifier() == "cosmokit"
            && matches!(edge.target(), ModuleTarget::External(name) if name == "cosmokit")
    }));
}

#[test]
fn fails_closed_with_an_exact_phase_and_no_partial_graph() {
    let root = adversarial_root();
    let package = PackageReader::new()
        .read(PackageSource::path(&root.join("package.json")))
        .unwrap();
    let builder = ModuleGraphBuilder::new();

    let nonliteral = builder
        .build_from_entry(&package, &root, "./nonliteral.mjs")
        .expect_err("runtime-computed imports are not cacheable graph edges");
    assert!(matches!(
        nonliteral,
        ModuleGraphError::NonLiteralDynamicImport { .. }
    ));
    assert_eq!(nonliteral.phase(), ModuleGraphPhase::AnalyzeModule);
    assert_eq!(
        nonliteral.terminal_state(),
        ModuleGraphTerminalState::Failed
    );

    let missing = builder
        .build_from_entry(&package, &root, "./missing.mjs")
        .expect_err("missing relative imports fail the whole graph");
    assert_eq!(missing.phase(), ModuleGraphPhase::ResolveImport);
    assert_eq!(missing.terminal_state(), ModuleGraphTerminalState::Failed);

    let invalid = builder
        .build_from_entry(&package, &root, "./invalid.mjs")
        .expect_err("invalid source fails before graph publication");
    assert_eq!(invalid.phase(), ModuleGraphPhase::ParseModule);
    assert_eq!(invalid.terminal_state(), ModuleGraphTerminalState::Failed);

    let escape = builder
        .build_from_entry(&package, &root, "./escape.mjs")
        .expect_err("a symlink outside the package cannot become a module identity");
    assert_eq!(escape.phase(), ModuleGraphPhase::ResolveEntry);
    assert_eq!(escape.terminal_state(), ModuleGraphTerminalState::Failed);

    let commonjs = builder
        .build_from_entry(&package, &root, "./common.cjs")
        .expect_err("the ESM graph does not silently accept CommonJS");
    assert_eq!(commonjs.phase(), ModuleGraphPhase::ParseModule);
    assert_eq!(commonjs.terminal_state(), ModuleGraphTerminalState::Failed);
}

#[test]
fn exact_export_resolution_is_ordered_and_fail_closed() {
    let root = adversarial_root();
    let blocked = PackageReader::new()
        .read(PackageSource::bytes(
            br#"{"name":"blocked","exports":{"import":null,"default":"./missing.mjs"}}"#,
        ))
        .unwrap();
    let error = ModuleGraphBuilder::new()
        .build_package_subpath(&blocked, &root, ".", ["import"])
        .expect_err("the first active blocked condition is authoritative");
    assert_eq!(error.phase(), ModuleGraphPhase::ResolveEntry);

    let cordis_root = cordis_root();
    let cordis = PackageReader::new()
        .read(PackageSource::path(&cordis_root.join("package.json")))
        .unwrap();
    let pattern = ModuleGraphBuilder::new()
        .build_package_subpath(&cordis, &cordis_root, "./src/context", ["import"])
        .expect_err("wildcard matching belongs to the package resolver stage");
    assert_eq!(pattern.phase(), ModuleGraphPhase::ResolveEntry);
    assert!(pattern.to_string().contains("subpath pattern matching"));
}

#[test]
fn discovers_export_from_and_export_star_as_static_edges() {
    let root = adversarial_root();
    let package = PackageReader::new()
        .read(PackageSource::path(&root.join("package.json")))
        .unwrap();
    let graph = ModuleGraphBuilder::new()
        .build_from_entry(&package, &root, "./exports.mjs")
        .unwrap();

    assert_eq!(graph.modules().len(), 2);
    let edges = graph.module("./exports.mjs").unwrap().edges();
    assert_eq!(edges.len(), 2);
    assert!(edges.iter().all(|edge| {
        edge.kind() == ModuleEdgeKind::Static
            && edge.specifier() == "./exported.mjs"
            && matches!(edge.target(), ModuleTarget::Internal(id) if id.as_str() == "./exported.mjs")
    }));
}

#[test]
fn nested_conditional_export_falls_back_on_inner_no_match() {
    let root = adversarial_root();
    let package = PackageReader::new()
        .read(PackageSource::bytes(
            br#"{
                "name": "nested-fallback",
                "type": "module",
                "exports": {
                    ".": {
                        "import": {
                            "browser": "./missing.mjs"
                        },
                        "default": "./exported.mjs"
                    }
                }
            }"#,
        ))
        .expect("read manifest");

    let graph = ModuleGraphBuilder::new()
        .build_package_subpath(&package, &root, ".", ["import"])
        .expect("inner NoMatch must fall back to sibling default branch");
    assert_eq!(graph.entry().as_str(), "./exported.mjs");
}
