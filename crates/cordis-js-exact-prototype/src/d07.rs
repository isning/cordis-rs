//! Executable evidence for the mixed native and pinned T062 Loader plan.

use super::*;
use cordis_loader::package_catalog::PreparedTargetCatalogBuilder;
use cordis_loader::resolver::PluginRequest;
use cordis_loader::{LoadPlanBuilder, ManagedStartupState, PluginEntry};
use cordis_package::{CatalogResolveError, PreparedTargetIdentity, Sha256Digest};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};

const JS_RESTART: &str = "ui-brand-official";
const NATIVE: &str = "d07-native";
const INVENTORY: &[u8] = include_bytes!("../../../docs/research/cordis-rs/dsh-web-inventory.json");

#[derive(Default, serde::Serialize)]
struct Graph {
    #[serde(skip)]
    root_url: String,
    #[serde(skip)]
    fixture_url: String,
    modules: BTreeMap<String, BTreeSet<String>>,
    edges: BTreeSet<[String; 3]>,
}

impl Graph {
    fn url(&self, value: &str) -> String {
        if let Some(path) = value.strip_prefix(&self.fixture_url) {
            return format!("fixture:/{path}");
        }
        value
            .strip_prefix(&self.root_url)
            .map_or_else(|| value.to_owned(), |path| format!("dsh:/{path}"))
    }
}

static GRAPH: parking_lot::Mutex<Option<Graph>> = parking_lot::Mutex::new(None);

pub(super) fn record_edge(referrer: &str, specifier: &str, resolved: &str) {
    if let Some(graph) = GRAPH.lock().as_mut() {
        let referrer = graph.url(referrer);
        // Actor-generated activation and cleanup URLs carry transient IDs.
        // The package graph consists of resolutions made by DSH modules.
        if referrer.starts_with("dsh:/") {
            graph
                .edges
                .insert([referrer, graph.url(specifier), graph.url(resolved)]);
        }
    }
}

pub(super) fn record_load(
    url: &ModuleSpecifier,
    response: ModuleLoadResponse,
) -> ModuleLoadResponse {
    if GRAPH.lock().is_none() {
        return response;
    }
    fn observe(url: &ModuleSpecifier, source: &ModuleSource) {
        if let Some(graph) = GRAPH.lock().as_mut() {
            let url = graph.url(url.as_str());
            graph
                .modules
                .entry(url)
                .or_default()
                .insert(Sha256Digest::of(source.code.as_bytes()).to_hex());
        }
    }
    match response {
        ModuleLoadResponse::Sync(result) => {
            if let Ok(source) = &result {
                observe(url, source);
            }
            ModuleLoadResponse::Sync(result)
        }
        ModuleLoadResponse::Async(future) => {
            let url = url.clone();
            ModuleLoadResponse::Async(Box::pin(async move {
                let source = future.await?;
                observe(&url, &source);
                Ok(source)
            }))
        }
    }
}

fn hash_file_streaming(path: &std::path::Path) -> anyhow::Result<Sha256Digest> {
    use sha2::Digest as _;
    let mut file = cordis_bundle::safe_fs::open_regular_file(
        path,
        cordis_bundle::safe_fs::SymlinkPolicy::Follow,
    )?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(Sha256Digest::from_bytes(hasher.finalize().into()))
}

#[derive(Clone)]
struct Native {
    applied: Arc<AtomicUsize>,
    cleaned: Arc<AtomicUsize>,
}

impl Plugin for Native {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
        self.applied.fetch_add(1, Ordering::SeqCst);
        let cleaned = self.cleaned.clone();
        drop(
            ctx.effect_sync(move || {
                cleaned.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap(),
        );
        Ok(())
    }
}

#[test]
fn streaming_self_digest_matches_in_memory_without_external_sha256sum() {
    let dir = std::env::temp_dir().join(format!(
        "cordis-d07-digest-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp digest dir");
    let sample = dir.join("sample.bin");
    let payload: Vec<u8> = (0..(192 * 1024 + 37))
        .map(|idx| ((idx * 131 + 17) & 0xff) as u8)
        .collect();
    std::fs::write(&sample, &payload).expect("write multi-chunk sample");
    let streamed = hash_file_streaming(&sample).expect("stream-hash sample");
    let expected = Sha256Digest::of(&payload);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(streamed, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the pinned built DSH checkout"]
async fn mixed_pinned_plan() {
    tokio::time::timeout(std::time::Duration::from_secs(90), exercise())
        .await
        .expect("mixed plan timed out");
}

async fn exercise() {
    let upstream = std::path::PathBuf::from(std::env::var_os("CORDIS_D07_DSH_ROOT").unwrap());
    let inventory: Value = serde_json::from_slice(INVENTORY).unwrap();
    let entries = inventory["entries"].as_array().unwrap();
    let domain = V8CompatibilityDomainId::new("acceptance/d07").unwrap();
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
    *GRAPH.lock() = Some(Graph {
        root_url: ModuleSpecifier::from_directory_path(&upstream)
            .unwrap()
            .to_string(),
        fixture_url: ModuleSpecifier::from_directory_path(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures"),
        )
        .unwrap()
        .to_string(),
        ..Graph::default()
    });
    let composition =
        DshWebComposition::prepare(&upstream, INVENTORY, domain, executor.clone()).unwrap();
    assert_eq!(
        composition.prepared_plugins().count(),
        entries.len(),
        "{:?}",
        composition.failures().collect::<Vec<_>>()
    );
    let disabled = composition
        .rows()
        .iter()
        .map(|row| (row.id().to_owned(), row.enablement() != "enabled"))
        .collect();
    let (_, catalog, mut ids) = composition.into_managed_plan(&disabled).unwrap();
    let mut builder = LoadPlanBuilder::new();
    let mut native_entry = PluginEntry::new(Value::Null);
    native_entry.key = Some(NATIVE.to_owned());
    let native_id = builder.add_plugin(None, native_entry).unwrap();
    let binary = std::env::current_exe().unwrap();
    let native_digest = hash_file_streaming(&binary).unwrap();
    let mut declarations = vec![(
        NATIVE.to_owned(),
        native_id,
        serde_json::json!({
            "artifactSha256": native_digest.to_hex(),
            "package": env!("CARGO_PKG_NAME"),
            "entrypoint": "d07::Native",
        }),
    )];
    for row in entries {
        let key = row["id"].as_str().unwrap();
        let (_, entry) = ids.remove(key).unwrap();
        let id = builder.add_plugin(None, entry).unwrap();
        let identity = catalog.binding(key).unwrap().identity();
        let built_entry_digest =
            hash_file_streaming(&upstream.join(identity.entrypoint())).unwrap();
        declarations.push((
            key.to_owned(),
            id,
            serde_json::json!({
                "package": identity.package_name(),
                "module": row["module"],
                "entrypoint": identity.entrypoint(),
                "builtEntrySha256": built_entry_digest.to_hex(),
                "trackedPackageSha256": identity.artifact_sha256().to_hex(),
            }),
        ));
    }
    let plan = builder.finish().unwrap();
    let applied = Arc::new(AtomicUsize::new(0));
    let cleaned = Arc::new(AtomicUsize::new(0));
    let native = Native {
        applied: applied.clone(),
        cleaned: cleaned.clone(),
    };
    let mut native_catalog = PreparedTargetCatalogBuilder::new();
    native_catalog
        .add_ready(
            PreparedTargetIdentity::without_entry_source(
                NATIVE,
                env!("CARGO_PKG_NAME"),
                Some(env!("CARGO_PKG_VERSION")),
                native_digest,
                "d07::Native",
                "native-rust",
                "static-rust",
                "native-rust",
                "linux-x86_64",
            )
            .unwrap(),
            move |request: PluginRequest<'_>| {
                assert!(request.config().is_null() && request.inject().is_empty());
                Plugin::prepare(&native, ()).unwrap();
                Ok(cordis_core::PreparedPlugin::from_input(native.clone(), ()))
            },
        )
        .unwrap();
    let native_catalog = native_catalog.finish();
    let resolve = |request: PluginRequest<'_>| -> Result<Option<cordis_core::PreparedPlugin>, CatalogResolveError> {
        if request.resolve_key() == NATIVE {
            cordis_loader::resolver::PluginResolver::resolve(&native_catalog, request)
        } else {
            cordis_loader::resolver::PluginResolver::resolve(&catalog, request)
        }
    };
    let root = Context::new();
    let load = plan.load_managed(&root, &resolve).await;
    assert_eq!(load.startup().len(), declarations.len());
    let old = load.entry(&declarations[0].1).unwrap();
    assert_eq!(old.state(), Some(FiberState::Active));
    assert_eq!(applied.load(Ordering::SeqCst), 1);
    let native_fiber = old.fiber_id().unwrap();
    let replacement = old.restart(&resolve).await.unwrap();
    assert_eq!(replacement.fiber_id().unwrap(), native_fiber);
    assert_eq!(replacement.state(), Some(FiberState::Active));
    assert!(old.state().is_none());
    assert_eq!(applied.load(Ordering::SeqCst), 2);
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    let (_, js_id, _) = declarations
        .iter()
        .find(|(key, _, _)| key == JS_RESTART)
        .unwrap();
    let js = load.entry(js_id).unwrap();
    let js_fiber = js.fiber_id().unwrap();
    let (old_instance, old_generation) = executor.routed_generation(&js_fiber).unwrap();
    let new_js = js.restart(&resolve).await.unwrap();
    assert!(js.state().is_none());
    assert_eq!(new_js.fiber_id().unwrap(), js_fiber);
    assert_eq!(new_js.state(), Some(FiberState::Active));
    let (new_instance, new_generation) = executor.routed_generation(&js_fiber).unwrap();
    assert_ne!(old_instance, new_instance);
    assert!(old_generation.validate().is_err());
    assert!(new_generation.validate().is_ok());

    let running = root.runtime_snapshot();
    let mut rows = Vec::new();
    let mut routes = Vec::new();
    for ((key, id, identity), startup) in declarations.iter().zip(load.startup()) {
        assert_eq!(id, startup.id());
        let fiber_id = load.entry(id).and_then(|entry| entry.fiber_id());
        let record = fiber_id.as_ref().map(|id| {
            running
                .fibers()
                .iter()
                .find(|fiber| fiber.id() == id)
                .unwrap()
        });
        let (state, missing) = match startup.state() {
            ManagedStartupState::Active | ManagedStartupState::Pending => {
                let record = record.unwrap();
                assert!(matches!(
                    record.state(),
                    FiberState::Active | FiberState::Pending
                ));
                (format!("{:?}", record.state()), record.missing_services())
            }
            ManagedStartupState::Disabled => ("Disabled".to_owned(), &[][..]),
            other => panic!("unexpected startup state {key}: {other:?}"),
        };
        let route = if state == "Active" && key != NATIVE {
            let (instance, generation) = executor
                .routed_generation(fiber_id.as_ref().unwrap())
                .unwrap();
            routes.push(generation);
            Some(instance)
        } else {
            None
        };
        rows.push(serde_json::json!({
            "id": key, "identity": identity, "state": state, "missingServices": missing,
            "restartCount": u64::from(key == NATIVE || key == JS_RESTART),
            "instance": route,
        }));
    }
    let outcomes = cordis_core::__internal::dispose_fiber_graph_with_outcomes_after(&root, async {
        let failures = executor.drain_foreground_effects(None, None).await.unwrap();
        assert!(
            failures.is_empty(),
            "DSH guest cleanup failed: {failures:?}"
        );
    })
    .await
    .unwrap();
    assert!(outcomes.is_empty(), "DSH Core cleanup failed: {outcomes:?}");
    load.dispose().await.unwrap();
    assert!(routes.iter().all(|guard| guard.validate().is_err()));
    assert_eq!(cleaned.load(Ordering::SeqCst), 2);
    for ((_, id, _), row) in declarations.iter().zip(&mut rows) {
        assert!(load.entry(id).is_none());
        row["terminal"] = serde_json::json!(if row["state"] == "Disabled" {
            "not-admitted"
        } else {
            "withdrawn"
        });
    }
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    let closed: Vec<_> = terminal
        .events()
        .iter()
        .filter(|event| event.phase() == V8ActorPhase::InstanceClosed)
        .filter_map(|event| event.instance())
        .collect();
    let mut allocated: Vec<_> = terminal
        .events()
        .iter()
        .filter(|event| event.phase() == V8ActorPhase::InstanceAllocated)
        .filter_map(|event| event.instance())
        .collect();
    let mut sorted_closed = closed.clone();
    allocated.sort_unstable();
    sorted_closed.sort_unstable();
    assert_eq!(allocated, sorted_closed);
    for instance in rows
        .iter()
        .filter_map(|row| row["instance"].as_u64())
        .chain([old_instance])
    {
        assert_eq!(
            closed.iter().filter(|closed| **closed == instance).count(),
            1
        );
    }
    let graph = GRAPH.lock().take().unwrap();
    assert!(graph.modules.len() > entries.len());
    assert!(!graph.edges.is_empty());
    let terminal_runtime = root.runtime_snapshot();
    let actor_counts = [
        terminal.live_domains(),
        terminal.live_instances(),
        terminal.live_context_handles(),
        terminal.live_generation_handles(),
        terminal.live_isolate_handles(),
        terminal.unjoined_actor_threads(),
    ];
    assert_eq!(actor_counts, [0; 6]);
    assert_eq!(terminal_runtime.fibers().len(), 1);
    assert_eq!(terminal_runtime.services().len(), 0);
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert!(terminal.terminal_cleanup_error().is_none());
    assert!(
        terminal
            .terminal_domain_ledger()
            .as_object()
            .unwrap()
            .values()
            .all(|v| v.as_u64() == Some(0)),
        "terminal ledger: {}",
        terminal.terminal_domain_ledger()
    );
    let receipt = serde_json::json!({
        "schemaVersion": 1,
        "scope": "t062-web-statically-enabled",
        "environment": "node-backed-web-t059",
        "upstreamRevision": inventory["generatedFrom"]["revision"],
        "nativeLifecycle": { "applied": applied.load(Ordering::SeqCst), "cleaned": cleaned.load(Ordering::SeqCst) },
        "jsRestart": { "row": JS_RESTART, "oldInstance": old_instance, "newInstance": new_instance },
        "allocated": allocated,
        "closed": sorted_closed,
        "inventorySha256": inventory["inventorySha256"],
        "rows": rows,
        "graphSha256": Sha256Digest::of(&serde_json::to_vec(&serde_json::to_value(&graph).unwrap()).unwrap()).to_hex(),
        "graph": graph,
        "terminal": {
            "fibers": terminal_runtime.fibers().len(),
            "services": terminal_runtime.services().len(),
            "state": format!("{:?}", terminal.terminal()),
            "actor": actor_counts,
            "cleanupError": terminal.terminal_cleanup_error(),
            "preDropLedger": terminal.terminal_domain_ledger(),
        },
    });
    let raw_trace_path = std::path::PathBuf::from(std::env::var_os("CORDIS_D07_TRACE").unwrap());
    let trace_path = if raw_trace_path
        .parent()
        .is_none_or(|parent| parent.as_os_str().is_empty())
    {
        std::path::Path::new(".").join(&raw_trace_path)
    } else {
        raw_trace_path
    };
    cordis_bundle::safe_fs::ensure_parent_dirs_nofollow(&trace_path).unwrap();
    cordis_bundle::safe_fs::write_file_atomic(
        &trace_path,
        &serde_json::to_vec_pretty(&receipt).unwrap(),
        0o600,
    )
    .unwrap();
}
