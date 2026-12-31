//! T066 original DSH client boot graph through the live unchanged Host service.

use std::{collections::BTreeSet, path::PathBuf, process::Command, sync::Arc};

use cordis_core::{Context, FiberHandle, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    DshWebComposition, V8ActorError, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId,
    V8CompatibilityDomainOptions, V8EnvironmentProfile, V8GuestConfig, V8LoaderCatalogEntry,
};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

const INVENTORY: &[u8] = include_bytes!("../../../docs/research/cordis-rs/dsh-web-inventory.json");

#[derive(Deserialize, Serialize)]
struct RevisionInput {
    entries: Vec<RevisionEntry>,
    batches: Vec<RevisionBatch>,
}

#[derive(Deserialize, Serialize)]
struct RevisionEntry {
    id: String,
    url: String,
    rev: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    inject: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    immediately: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    external: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
struct RevisionBatch {
    phase: String,
    url: String,
    rev: String,
    entries: Vec<String>,
}

fn original_graph_revision(graph: &serde_json::Value) -> String {
    let input: RevisionInput = serde_json::from_value(serde_json::json!({
        "entries": graph["entries"],
        "batches": graph["batches"],
    }))
    .expect("official WebBootGraph revision input");
    let bytes = serde_json::to_vec(&input).expect("serialize official revision input");
    let digest = format!("{:x}", Sha1::digest(bytes));
    digest[..12].to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires the unchanged pinned DSH checkout"]
async fn unchanged_client_modules_publishes_the_original_boot_graph() {
    let upstream =
        PathBuf::from(std::env::var_os("CORDIS_T066_DSH_ROOT").expect("CORDIS_T066_DSH_ROOT"));
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let reference = Command::new("node")
        .arg(manifest.join("scripts/t066-node-catalog.mjs"))
        .arg(&upstream)
        .arg(manifest.join("../../docs/research/cordis-rs/dsh-web-inventory.json"))
        .output()
        .expect("run the Node catalog oracle");
    assert!(
        reference.status.success(),
        "Node catalog oracle failed: {}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let expected: serde_json::Value =
        serde_json::from_slice(&reference.stdout).expect("Node catalog graph");
    let domain = V8CompatibilityDomainId::new("acceptance/t066-client-boot").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059)
                .with_host_modules(
                    [(
                        "@deepseek-ai/cordis".to_owned(),
                        "cordis:host".parse().unwrap(),
                    )]
                    .into_iter()
                    .collect(),
                )
                .with_idle_event_loop_progress(false),
        )
        .unwrap(),
    );
    let composition =
        DshWebComposition::prepare(&upstream, INVENTORY, domain.clone(), Arc::clone(&executor))
            .unwrap();
    let root = Context::new();
    let base_url = deno_core::ModuleSpecifier::from_directory_path(&upstream)
        .expect("DSH checkout path")
        .to_string();
    let loader_entries = composition
        .rows()
        .iter()
        .filter(|row| row.enablement() == "enabled")
        .map(|row| {
            let module_url =
                deno_core::ModuleSpecifier::from_file_path(upstream.join(row.entrypoint()))
                    .expect("DSH module path")
                    .to_string();
            V8LoaderCatalogEntry::new(row.module(), &base_url, module_url)
        })
        .collect();
    let loader_plugin = ForeignPlugin::new("environment/loader-catalog", Arc::clone(&executor));
    let loader_definition = Plugin::prepare(
        &loader_plugin,
        V8GuestConfig::loader_catalog_provider(domain, loader_entries, serde_json::Map::new()),
    )
    .expect("loader environment adapter preparation");
    let loader_fiber = root
        .spawn(PreparedPlugin::from_input(loader_plugin, loader_definition))
        .await
        .expect("loader environment adapter activation");
    assert_eq!(loader_fiber.state(), cordis_core::FiberState::Active);
    let mut admitted = Vec::<(String, FiberHandle)>::new();
    for (row, preparation) in composition.into_ordered_occurrences() {
        if row.enablement() != "enabled" {
            continue;
        }
        let prepared = preparation.unwrap_or_else(|failure| {
            panic!(
                "package `{}` row `{}` failed at {} / {}: {}",
                row.package(),
                row.id(),
                failure.phase().as_str(),
                failure.terminal_state().as_str(),
                failure.diagnostic(),
            )
        });
        let handle =
            cordis_core::__internal::admit_prepared_retaining_initial_failure(&root, prepared)
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "package `{}` row `{}` admission failed: {error}",
                        row.package(),
                        row.id()
                    )
                });
        admitted.push((row.id().to_owned(), handle));
    }
    let settlement = admitted.iter().map(|(_, fiber)| fiber.ready());
    tokio::time::timeout(std::time::Duration::from_secs(60), join_all(settlement))
        .await
        .expect("official Host graph settlement timed out");

    let client_modules = admitted
        .iter()
        .find(|(row, _)| row == "modules")
        .map(|(_, fiber)| fiber)
        .expect("modules row");
    assert_eq!(client_modules.state(), cordis_core::FiberState::Active);

    let caller = admitted
        .iter()
        .find(|(row, _)| row == "timer")
        .map(|(_, fiber)| fiber)
        .expect("official timer row was not admitted");
    let diagnostics = executor.take_generation_handles();
    assert!(!diagnostics.is_empty());
    assert_eq!(executor.snapshot().live_generation_handles(), 0);
    let graph = executor
        .call_service_json(caller, "clientModules", "graph", Vec::new())
        .await
        .expect("clientModules.graph() must remain available through its real V8 Service");

    let revision = graph["rev"].as_str().expect("boot graph revision");
    assert!(!revision.is_empty());
    assert_eq!(graph["release"]["version"], "0.2.2-rc.1");
    let entries = graph["entries"].as_array().expect("boot graph entries");
    let batches = graph["batches"].as_array().expect("boot graph batches");
    assert_eq!(
        revision,
        expected["rev"].as_str().expect("Node graph revision")
    );
    assert_eq!(
        graph, expected,
        "live Host graph must equal the same-input Node graph"
    );
    assert_eq!(revision, original_graph_revision(&graph));
    assert_eq!(entries.len(), 73);
    assert_eq!(batches.len(), 3);

    let entry_ids = entries
        .iter()
        .map(|entry| entry["id"].as_str().expect("entry id"))
        .collect::<Vec<_>>();
    assert_eq!(
        entry_ids.iter().copied().collect::<BTreeSet<_>>().len(),
        entry_ids.len()
    );
    assert!(entry_ids.contains(&"@deepseek-ai/dsh-client-modules"));
    for entry in entries {
        assert!(
            entry["url"]
                .as_str()
                .is_some_and(|url| url.starts_with("plugins/"))
        );
        assert!(entry["rev"].as_str().is_some_and(|rev| !rev.is_empty()));
        for dependency in entry["inject"].as_array().into_iter().flatten() {
            assert!(!dependency.as_str().expect("inject id").is_empty());
        }
    }
    let batched = batches
        .iter()
        .flat_map(|batch| {
            assert!(matches!(
                batch["phase"].as_str(),
                Some("bootstrap" | "application")
            ));
            assert!(
                batch["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("plugins/"))
            );
            batch["entries"]
                .as_array()
                .expect("batch entries")
                .iter()
                .map(|entry| entry.as_str().expect("batch entry id"))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        batched.iter().copied().collect::<BTreeSet<_>>(),
        entry_ids.iter().copied().collect::<BTreeSet<_>>(),
    );
    assert_eq!(batched.len(), entry_ids.len());
    eprintln!(
        "T066 boot graph rev={revision} entries={} batches={}",
        entries.len(),
        batches.len(),
    );

    let failure = executor
        .call_service_json(caller, "clientModules", "absentMethod", Vec::new())
        .await
        .expect_err("missing official Service method must fail visibly");
    assert!(
        matches!(
            &failure,
            V8ActorError::Guest { phase, diagnostic }
                if *phase == "service-call"
                    && diagnostic.contains("TypeError: Service method is not callable")
        ),
        "{failure:?}"
    );
    assert_eq!(caller.state(), cordis_core::FiberState::Active);
    assert_eq!(client_modules.state(), cordis_core::FiberState::Active);
    let graph_after_failure = executor
        .call_service_json(caller, "clientModules", "graph", Vec::new())
        .await
        .expect("service-call failure must not poison the caller or provider");
    assert_eq!(graph_after_failure, graph);

    cordis_core::__internal::dispose_fiber_graph(&root)
        .await
        .unwrap();
    assert!(matches!(
        executor
            .call_service_json(caller, "clientModules", "graph", Vec::new())
            .await,
        Err(V8ActorError::StaleGeneration)
    ));
    executor.shutdown().await.unwrap();
    assert!(root.runtime_snapshot().services().is_empty());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_domain_leases(), 0);
    assert_eq!(terminal.live_explicit_runtimes(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
