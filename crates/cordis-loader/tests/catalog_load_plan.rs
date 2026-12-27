//! One catalog resolver feeding the existing Loader outcome line.

use std::convert::Infallible;
use std::future::ready;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::{FiberState, Plugin, PreparedPlugin};
use cordis_loader::outcome::{EntryOutcome, LoaderFailure};
use cordis_loader::package_catalog::{
    CatalogBuildError, PreparedTargetCatalogBuilder, PreparedTargetIdentity, PreparedTargetSpec,
    TargetFailure, TargetPhase,
};
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, PluginEntry};
use cordis_package::{ModuleGraphBuilder, PackageReader, PackageSource, Sha256Digest};
use serde_json::Value;

const DECLARED_PACKAGE_DIGEST: &str =
    "2d9b4d69cb6f6ddb253252a417449c9cd5e094c37249f37298271ccdef482824";
const ENTRY_DIGEST: &str = "71cea0f5b2a8fb499294c2b48ac12732e42699fa1175d6dfc3bd3fcfab36e113";
const GRAPH_DIGEST: &str = "00e40b909d6c659972031585bfa3dbccc900a8f52f6086027acf8354c2e27e4d";

struct CatalogProbe {
    applies: Arc<AtomicUsize>,
}

struct FailingLifecycle;

impl Plugin for FailingLifecycle {
    type Config = Value;
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn prepare(&self, _: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(())
    }

    async fn apply(
        &self,
        _: cordis_core::Context,
        _: &Self::Input,
    ) -> Result<(), Self::ApplyError> {
        Err(std::io::Error::other("controlled lifecycle failure"))
    }
}

impl Plugin for CatalogProbe {
    type Config = Value;
    type Input = Value;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    fn apply(
        &self,
        _: cordis_core::Context,
        config: &Self::Input,
    ) -> impl Future<Output = Result<(), Self::ApplyError>> + Send {
        assert_eq!(config["occurrence"].as_u64(), Some(1));
        self.applies.fetch_add(1, Ordering::Relaxed);
        ready(Ok(()))
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the unchanged T004 fixture checkout; see crate README"]
async fn unchanged_t004_package_resolves_through_one_catalog_and_load_plan() {
    let root = Path::new(
        &std::env::var("CORDIS_T004_FIXTURE_ROOT")
            .expect("CORDIS_T004_FIXTURE_ROOT must name the unchanged T004 package"),
    )
    .canonicalize()
    .unwrap();
    let entry = root.join("run-official.mjs");
    assert_eq!(
        Sha256Digest::of(&std::fs::read(&entry).unwrap()).to_hex(),
        ENTRY_DIGEST
    );

    let content: Sha256Digest = DECLARED_PACKAGE_DIGEST.parse().unwrap();
    let package = PackageReader::new()
        .read(PackageSource::path(&root.join("package.json")).with_content_identity(Some(content)))
        .unwrap();
    let graph = ModuleGraphBuilder::new()
        .build_from_entry(&package, &root, "./run-official.mjs")
        .unwrap();
    let graph_digest = graph.graph_sha256().to_hex();
    assert_eq!(graph_digest, GRAPH_DIGEST);
    let identity = PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: "r5-fixture",
        package_name: package.name(),
        package_version: package.version(),
        artifact_sha256: content,
        entrypoint: graph.entry().as_str(),
        module_graph_sha256: Some(graph.graph_sha256()),
        executor_id: "v8",
        executor_abi: "cordis-js-v8@1",
        semantic_profile: "cordis@4.0.0-rc.13-exact",
        environment_profile: "node-esm",
    })
    .unwrap();

    let applies = Arc::new(AtomicUsize::new(0));
    let probe_applies = Arc::clone(&applies);
    let mut catalog = PreparedTargetCatalogBuilder::new();
    catalog
        .add_ready(identity, move |request: PluginRequest<'_>| {
            assert!(
                request.inject().is_empty(),
                "package imports are not Service injects"
            );
            Ok(PreparedPlugin::from_input(
                CatalogProbe {
                    applies: Arc::clone(&probe_applies),
                },
                request.config().clone(),
            ))
        })
        .unwrap();
    let catalog = catalog.finish();

    let mut plan = LoadPlanBuilder::new();
    let mut declaration = PluginEntry::new(serde_json::json!({"occurrence": 1}));
    declaration.key = Some("r5-fixture".into());
    let entry_id = plan.add_plugin(None, declaration).unwrap();
    let plan = plan.finish().unwrap();
    let runtime = cordis_core::Context::new();
    let outcome = plan.load(&runtime, &catalog).await;

    assert!(outcome.is_ok());
    let EntryOutcome::Spawned {
        resolve_key,
        fiber_handle,
        ..
    } = outcome.entry(&entry_id).unwrap()
    else {
        panic!("real package target did not produce the Loader outcome")
    };
    assert_eq!(resolve_key, "r5-fixture");
    assert_eq!(fiber_handle.state(), FiberState::Active);
    assert_eq!(applies.load(Ordering::Relaxed), 1);
    assert_eq!(
        catalog
            .binding("r5-fixture")
            .unwrap()
            .identity()
            .package_name(),
        "@r5/cordis-exact-fixtures"
    );
    assert_eq!(
        catalog
            .binding("r5-fixture")
            .unwrap()
            .identity()
            .artifact_sha256(),
        content
    );

    fiber_handle.dispose().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn prepared_failure_keeps_its_phase_in_the_single_loader_outcome() {
    let identity = PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: "broken-js",
        package_name: "broken-js",
        package_version: Some("1.0.0"),
        artifact_sha256: Sha256Digest::of(b"artifact"),
        entrypoint: "./index.mjs",
        module_graph_sha256: Some(Sha256Digest::of(b"graph")),
        executor_id: "v8",
        executor_abi: "cordis-js-v8@1",
        semantic_profile: "cordis@4.0.0-rc.13-exact",
        environment_profile: "node-esm",
    })
    .unwrap();
    let failure = TargetFailure::new(TargetPhase::Compile, "controlled compile failure").unwrap();
    let mut catalog = PreparedTargetCatalogBuilder::new();
    catalog.add_failed(identity, failure).unwrap();
    let catalog = catalog.finish();

    let mut plan = LoadPlanBuilder::new();
    let mut declaration = PluginEntry::new(Value::Null);
    declaration.key = Some("broken-js".into());
    let entry_id = plan.add_plugin(None, declaration).unwrap();
    let outcome = plan
        .finish()
        .unwrap()
        .load(&cordis_core::Context::new(), &catalog)
        .await;

    let EntryOutcome::Failed { failure, .. } = outcome.entry(&entry_id).unwrap() else {
        panic!("failed target did not remain in the Loader outcome")
    };
    let LoaderFailure::Resolver(failure) = failure else {
        panic!("package failure escaped the resolver phase")
    };
    assert!(failure.diagnostic().contains("phase=compile"));
    assert!(failure.diagnostic().contains("terminal=failed"));
    assert!(failure.diagnostic().contains("controlled compile failure"));
    assert_eq!(
        outcome.entries().len(),
        1,
        "no second package outcome tree exists"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn every_boundary_keeps_one_loader_outcome_and_its_own_phase() {
    let mut catalog = PreparedTargetCatalogBuilder::new();
    for (key, phase) in [
        ("cannot-acquire", TargetPhase::Acquisition),
        ("wrong-integrity", TargetPhase::Integrity),
        ("untrusted", TargetPhase::Trust),
        ("cannot-compile", TargetPhase::Compile),
    ] {
        catalog
            .add_failed(
                target_identity(key),
                TargetFailure::new(phase, format!("{key} diagnostic")).unwrap(),
            )
            .unwrap();
    }
    catalog
        .add_ready(target_identity("bad-occurrence"), |_: PluginRequest<'_>| {
            Err(
                TargetFailure::new(TargetPhase::OccurrenceConfig, "occurrence config rejected")
                    .unwrap(),
            )
        })
        .unwrap();
    catalog
        .add_ready(
            target_identity("lifecycle-failure"),
            |_: PluginRequest<'_>| Ok(PreparedPlugin::from_input(FailingLifecycle, ())),
        )
        .unwrap();
    let catalog = catalog.finish();

    let declarations = [
        "cannot-acquire",
        "wrong-integrity",
        "untrusted",
        "cannot-compile",
        "bad-occurrence",
        "missing-key",
        "lifecycle-failure",
    ];
    let mut plan = LoadPlanBuilder::new();
    let ids = declarations
        .iter()
        .map(|key| {
            let mut declaration = PluginEntry::new(Value::Null);
            declaration.key = Some((*key).into());
            plan.add_plugin(None, declaration).unwrap()
        })
        .collect::<Vec<_>>();
    let outcome = plan
        .finish()
        .unwrap()
        .load(&cordis_core::Context::new(), &catalog)
        .await;

    assert_eq!(outcome.entries().len(), declarations.len());
    for (index, phase) in [
        TargetPhase::Acquisition,
        TargetPhase::Integrity,
        TargetPhase::Trust,
        TargetPhase::Compile,
        TargetPhase::OccurrenceConfig,
    ]
    .into_iter()
    .enumerate()
    {
        let EntryOutcome::Failed {
            failure: LoaderFailure::Resolver(failure),
            ..
        } = outcome.entry(&ids[index]).unwrap()
        else {
            panic!("target preparation failure escaped the resolver boundary")
        };
        assert!(
            failure
                .diagnostic()
                .contains(&format!("phase={}", phase.as_str())),
            "{}",
            failure.diagnostic()
        );
    }
    assert!(matches!(
        outcome.entry(&ids[5]).unwrap(),
        EntryOutcome::Failed {
            failure: LoaderFailure::UnresolvedKey { key },
            ..
        } if key == "missing-key"
    ));
    let EntryOutcome::Failed {
        failure: LoaderFailure::Spawn(failure),
        ..
    } = outcome.entry(&ids[6]).unwrap()
    else {
        panic!("initial lifecycle failure was mislabeled as resolution")
    };
    assert!(failure.to_string().contains("controlled lifecycle failure"));
}

#[test]
fn duplicate_catalog_keys_fail_instead_of_guessing_a_first_executor() {
    let mut catalog = PreparedTargetCatalogBuilder::new();
    catalog
        .add_failed(
            target_identity("same-key"),
            TargetFailure::new(TargetPhase::Compile, "first executor failed").unwrap(),
        )
        .unwrap();
    let error = catalog
        .add_failed(
            target_identity("same-key"),
            TargetFailure::new(TargetPhase::Compile, "second executor succeeded").unwrap(),
        )
        .unwrap_err();
    assert_eq!(
        error,
        CatalogBuildError::DuplicateResolveKey("same-key".into())
    );
}

#[test]
fn catalog_fingerprint_is_stable_and_includes_the_binding_result() {
    fn fingerprint(diagnostic: &str) -> String {
        let mut catalog = PreparedTargetCatalogBuilder::new();
        catalog
            .add_failed(
                target_identity("fingerprinted"),
                TargetFailure::new(TargetPhase::Compile, diagnostic).unwrap(),
            )
            .unwrap();
        catalog.finish().fingerprint().to_hex()
    }

    assert_eq!(fingerprint("same"), fingerprint("same"));
    assert_ne!(fingerprint("same"), fingerprint("different"));
}

#[test]
fn catalog_fingerprint_distinguishes_absent_optional_coordinates_from_sentinel_strings() {
    let base_artifact = Sha256Digest::of(b"artifact");
    let magic_graph = Sha256Digest::of(b"entry-source-unavailable");

    let without_graph = PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: "target-a",
        package_name: "@test/target-a",
        package_version: None,
        artifact_sha256: base_artifact,
        entrypoint: "entry-source-unavailable",
        module_graph_sha256: None,
        executor_id: "v8",
        executor_abi: "cordis-js-v8@1",
        semantic_profile: "cordis@4.0.0-rc.13-exact",
        environment_profile: "minimal-ecmascript",
    })
    .unwrap();
    let with_magic_graph = PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: "target-a",
        package_name: "@test/target-a",
        package_version: None,
        artifact_sha256: base_artifact,
        entrypoint: "entry-source-unavailable",
        module_graph_sha256: Some(magic_graph),
        executor_id: "v8",
        executor_abi: "cordis-js-v8@1",
        semantic_profile: "cordis@4.0.0-rc.13-exact",
        environment_profile: "minimal-ecmascript",
    })
    .unwrap();
    let with_version = PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: "target-a",
        package_name: "@test/target-a",
        package_version: Some("0.0.0"),
        artifact_sha256: base_artifact,
        entrypoint: "entry-source-unavailable",
        module_graph_sha256: None,
        executor_id: "v8",
        executor_abi: "cordis-js-v8@1",
        semantic_profile: "cordis@4.0.0-rc.13-exact",
        environment_profile: "minimal-ecmascript",
    })
    .unwrap();

    let fp_of = |identity: PreparedTargetIdentity| {
        let mut builder = PreparedTargetCatalogBuilder::new();
        builder
            .add_ready(identity, |_: PluginRequest<'_>| {
                Ok(PreparedPlugin::from_input(FailingLifecycle, ()))
            })
            .unwrap();
        builder.finish().fingerprint()
    };

    let fp_none = fp_of(without_graph);
    let fp_some = fp_of(with_magic_graph);
    let fp_ver = fp_of(with_version);
    assert_ne!(fp_none, fp_some);
    assert_ne!(fp_none, fp_ver);
    assert_ne!(fp_some, fp_ver);
}

fn target_identity(key: &str) -> PreparedTargetIdentity {
    let pkg = format!("@test/{key}");
    PreparedTargetIdentity::new(PreparedTargetSpec {
        resolve_key: key,
        package_name: &pkg,
        package_version: Some("1.0.0"),
        artifact_sha256: Sha256Digest::of(format!("artifact:{key}").as_bytes()),
        entrypoint: "./index.mjs",
        module_graph_sha256: Some(Sha256Digest::of(format!("graph:{key}").as_bytes())),
        executor_id: "v8",
        executor_abi: "cordis-js-v8@1",
        semantic_profile: "cordis@4.0.0-rc.13-exact",
        environment_profile: "minimal-ecmascript",
    })
    .unwrap()
}
