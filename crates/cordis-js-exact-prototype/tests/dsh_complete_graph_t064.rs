//! T064/T065 complete unchanged standard DSH Host graph acceptance.

use std::{path::PathBuf, sync::Arc};

use cordis_core::{Context, FiberHandle, FiberState};
use cordis_js_exact_prototype::{
    DshWebComposition, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId,
    V8EnvironmentProfile,
};
use futures::future::join_all;

const INVENTORY: &[u8] = include_bytes!("../../../docs/research/cordis-rs/dsh-web-inventory.json");

fn verified_inventory() -> std::borrow::Cow<'static, [u8]> {
    match std::env::var_os("CORDIS_T065_VERIFIED_INVENTORY") {
        Some(path) => {
            std::borrow::Cow::Owned(std::fs::read(path).expect("read T065 verified inventory"))
        }
        None => std::borrow::Cow::Borrowed(INVENTORY),
    }
}

#[derive(Debug)]
enum GraphOutcome {
    Active,
    Pending(String),
    Failed(String),
}

#[derive(Debug)]
struct RowOutcome {
    id: String,
    package: String,
    outcome: GraphOutcome,
    fiber: Option<FiberHandle>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires the unchanged pinned DSH checkout"]
async fn complete_unchanged_host_graph_converges_to_explainable_states() {
    let upstream = PathBuf::from(
        std::env::var_os("CORDIS_T065_DSH_ROOT")
            .or_else(|| std::env::var_os("CORDIS_T064_DSH_ROOT"))
            .expect("CORDIS_T065_DSH_ROOT or CORDIS_T064_DSH_ROOT"),
    );
    let domain = V8CompatibilityDomainId::new("acceptance/t064-complete-dsh-graph").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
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
    let inventory = verified_inventory();
    let composition =
        DshWebComposition::prepare(&upstream, &inventory, domain, Arc::clone(&executor)).unwrap();
    let inventory: serde_json::Value = serde_json::from_slice(&inventory).unwrap();
    let entries = inventory["entries"].as_array().unwrap();
    assert_eq!(
        composition.inventory_sha256(),
        inventory["inventorySha256"].as_str().unwrap()
    );
    assert_eq!(composition.rows().len(), entries.len());
    assert_eq!(composition.module_identities().count(), 196);
    assert_eq!(composition.package_identities().count(), 193);
    for (order, (row, source)) in composition.rows().iter().zip(entries).enumerate() {
        assert_eq!(row.order(), order);
        assert_eq!(row.id(), source["id"].as_str().unwrap());
        assert_eq!(row.module(), source["module"].as_str().unwrap());
        assert_eq!(row.package(), source["package"].as_str().unwrap());
        assert_eq!(
            row.entrypoint(),
            source["runtime"]["modulePath"].as_str().unwrap()
        );
        assert_eq!(
            row.package_content_sha256(),
            source["packageContentSha256"].as_str().unwrap()
        );
        assert_eq!(row.config(), source.get("config"));
        assert_eq!(row.enablement(), source["enablement"].as_str().unwrap());
        assert_eq!(row.disabled(), &source["disabled"]);
        assert_eq!(
            row.introduced_by(),
            source["source"]["introducedBy"].as_str().unwrap()
        );
        assert_eq!(
            row.last_modified_by(),
            source["source"]["lastModifiedBy"].as_str().unwrap()
        );
        assert_eq!(
            row.row_inject(),
            source["rowInject"]
                .as_array()
                .map(|entries| entries
                    .iter()
                    .map(|entry| entry.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>())
                .unwrap_or_default()
        );
        let declared_inject = match &source["runtime"]["inject"] {
            serde_json::Value::Array(entries) => entries
                .iter()
                .map(|entry| entry.as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            serde_json::Value::Object(entries) => entries.keys().cloned().collect(),
            serde_json::Value::Null => Vec::new(),
            value => panic!("invalid recorded runtime inject metadata: {value}"),
        };
        assert_eq!(row.declared_inject(), declared_inject);
    }
    let root = Context::new();
    let occurrences = composition.into_ordered_occurrences();
    // Admit every declaration before awaiting graph settlement, matching the
    // official Loader's start-first behavior while retaining exact row order.
    let mut outcomes = Vec::with_capacity(occurrences.len());
    for (row, preparation) in occurrences {
        if row.enablement() != "enabled" {
            outcomes.push(RowOutcome {
                id: row.id().to_owned(),
                package: row.package().to_owned(),
                outcome: GraphOutcome::Pending(format!(
                    "composition enablement={} disabled={}",
                    row.enablement(),
                    row.disabled()
                )),
                fiber: None,
            });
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
        let fiber =
            cordis_core::__internal::admit_prepared_retaining_initial_failure(&root, prepared)
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "package `{}` row `{}` admission failed: {error}",
                        row.package(),
                        row.id()
                    )
                });
        outcomes.push(RowOutcome {
            id: row.id().to_owned(),
            package: row.package().to_owned(),
            outcome: GraphOutcome::Pending("initial settlement in progress".into()),
            fiber: Some(fiber),
        });
    }
    let settled = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let readiness = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        use cordis_core::__internal::state_publication_sequence;

        loop {
            settled.lock().clear();
            let fibers = outcomes.iter().filter_map(|row| row.fiber.as_ref());
            let before = fibers
                .clone()
                .map(state_publication_sequence)
                .collect::<Vec<_>>();
            let results = join_all(fibers.clone().map(|fiber| {
                let settled = &settled;
                async move {
                    let result = fiber.ready().await;
                    settled.lock().push(fiber.id());
                    result
                }
            }))
            .await;
            // A provider can settle after an earlier consumer's ready() returned.
            // Repeat when any row published during collection so that the recorded
            // states all describe the same settled graph.
            if fibers.map(state_publication_sequence).eq(before) {
                break results;
            }
        }
    })
    .await;
    let readiness = readiness.unwrap_or_else(|_| {
        let unsettled = outcomes
            .iter()
            .filter_map(|row| {
                let fiber = row.fiber.as_ref()?;
                (!settled.lock().contains(&fiber.id())).then(|| {
                    let dependencies =
                        cordis_core::__internal::pending_dependency_diagnostics(fiber)
                            .into_iter()
                            .map(|diagnosis| format!("{diagnosis:?}"))
                            .collect::<Vec<_>>();
                    format!(
                        "row={} package={} fiber={:?} state={:?} dependencies={dependencies:?}",
                        row.id,
                        row.package,
                        fiber.id(),
                        fiber.state(),
                    )
                })
            })
            .collect::<Vec<_>>();
        let snapshot = executor.snapshot();
        let events = snapshot.events();
        let failures = events
            .iter()
            .filter_map(|event| event.diagnostic())
            .collect::<Vec<_>>();
        eprintln!("Actor diagnostics: {failures:#?}");
        eprintln!(
            "Last actor events: {:#?}",
            &events[events.len().saturating_sub(12)..]
        );
        panic!(
            "T065 graph failed to reach quiescence; unsettled fibers:\n{}",
            unsettled.join("\n"),
        );
    });
    for (row, readiness) in outcomes
        .iter_mut()
        .filter(|row| row.fiber.is_some())
        .zip(readiness)
    {
        let fiber = row.fiber.as_ref().unwrap();
        row.outcome = match readiness {
            Ok(FiberState::Active) => GraphOutcome::Active,
            Ok(FiberState::Pending) => {
                let diagnostic = cordis_core::__internal::pending_dependency_diagnostics(fiber)
                    .into_iter()
                    .map(|diagnosis| format!("{diagnosis:?}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                assert!(!diagnostic.is_empty());
                GraphOutcome::Pending(diagnostic)
            }
            Ok(state) => panic!(
                "package `{}` row `{}` did not converge: {state:?}",
                row.package, row.id
            ),
            Err(cordis_core::lifecycle::ReadyError::Apply(failure)) => {
                GraphOutcome::Failed(format!(
                    "lifecycle-activation/{:?}: {}",
                    failure.kind(),
                    failure.diagnostic()
                ))
            }
            Err(error) => panic!(
                "package `{}` row `{}` failed to reach graph quiescence: {error}",
                row.package, row.id
            ),
        };
    }

    let expected = 200;
    assert_eq!(outcomes.len(), expected);
    let active = outcomes
        .iter()
        .filter(|row| matches!(row.outcome, GraphOutcome::Active))
        .count();
    let pending = outcomes
        .iter()
        .filter(|row| matches!(row.outcome, GraphOutcome::Pending(_)))
        .count();
    let failed = outcomes
        .iter()
        .filter(|row| matches!(row.outcome, GraphOutcome::Failed(_)))
        .count();
    assert_eq!(active + pending + failed, expected);
    for row in &outcomes {
        eprintln!("T064 row {} {} {:?}", row.id, row.package, row.outcome);
    }
    assert_eq!((active, pending, failed), (145, 55, 0));
    assert!(
        outcomes
            .iter()
            .any(|row| row.id == "timer" && matches!(row.outcome, GraphOutcome::Active))
    );
    assert!(outcomes.iter().any(|row| {
        row.id == "settings-controller" && matches!(row.outcome, GraphOutcome::Active)
    }));
    for row in outcomes.iter().rev() {
        match &row.outcome {
            GraphOutcome::Active => {}
            GraphOutcome::Pending(diagnostic) | GraphOutcome::Failed(diagnostic) => {
                assert!(
                    !diagnostic.is_empty(),
                    "package `{}` row `{}` has an unexplained state",
                    row.package,
                    row.id,
                );
            }
        }
    }
    eprintln!("T064 graph outcomes: active={active} pending={pending} failed={failed}");

    for row in &outcomes {
        let Some(fiber) = &row.fiber else {
            continue;
        };
        assert_eq!(
            cordis_core::__internal::explicit_restart_count(fiber),
            0,
            "package `{}` row `{}` used an explicit restart before first settlement",
            row.package,
            row.id,
        );
    }

    let cleanup = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        cordis_core::__internal::dispose_fiber_graph(&root),
    )
    .await;
    if cleanup.is_err() {
        eprintln!("T064 cleanup actor {:?}", executor.snapshot());
        for fiber in root.runtime_snapshot().fibers() {
            if fiber.state() != FiberState::Disposed {
                eprintln!("T064 runtime pending {} {:?}", fiber.name(), fiber.state());
            }
        }
        for row in &outcomes {
            if let Some(fiber) = &row.fiber
                && fiber.state() != FiberState::Disposed
            {
                eprintln!("T064 cleanup pending {} {:?}", row.id, fiber.state());
            }
        }
        panic!("complete graph cleanup timed out");
    }
    cleanup.unwrap().unwrap();
    assert!(
        outcomes
            .iter()
            .filter_map(|row| row.fiber.as_ref())
            .all(|fiber| fiber.state() == FiberState::Disposed)
    );
    let runtime = root.runtime_snapshot();
    assert!(runtime.services().is_empty());
    assert_eq!(
        runtime.fibers().len(),
        1,
        "complete graph cleanup retains only the root Fiber, including after nested ctx.inject children"
    );
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    eprintln!(
        "T064 terminal: core_fibers={} core_services={} actor_domains={} actor_instances={} context_handles={} generation_handles={} isolate_handles={} unjoined_threads={}",
        runtime.fibers().len(),
        runtime.services().len(),
        terminal.live_domains(),
        terminal.live_instances(),
        terminal.live_context_handles(),
        terminal.live_generation_handles(),
        terminal.live_isolate_handles(),
        terminal.unjoined_actor_threads(),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires the unchanged pinned DSH checkout"]
async fn storage_domain_settles_before_its_backend_and_activates_when_it_arrives() {
    let upstream = PathBuf::from(
        std::env::var_os("CORDIS_T065_DSH_ROOT")
            .or_else(|| std::env::var_os("CORDIS_T064_DSH_ROOT"))
            .expect("CORDIS_T065_DSH_ROOT or CORDIS_T064_DSH_ROOT"),
    );
    let domain = V8CompatibilityDomainId::new("acceptance/t082-storage-domain").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059)
                .with_host_modules(
                    [(
                        "@deepseek-ai/cordis".to_owned(),
                        "cordis:host".parse().unwrap(),
                    )]
                    .into_iter()
                    .collect(),
                )
                .with_idle_event_loop_progress(true),
        )
        .unwrap(),
    );
    let inventory = verified_inventory();
    let composition =
        DshWebComposition::prepare(&upstream, &inventory, domain, Arc::clone(&executor)).unwrap();
    let mut occurrences = composition.into_ordered_occurrences();
    let root = Context::new();

    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let mut handles = Vec::new();
        for id in ["storage", "storage-domain", "storage-json"] {
            let index = occurrences
                .iter()
                .position(|(row, _)| row.id() == id)
                .unwrap();
            let (_, prepared) = occurrences.remove(index);
            let fiber = root.spawn(prepared.unwrap()).await.unwrap();
            assert_eq!(fiber.ready().await.unwrap(), FiberState::Active, "{id}");
            handles.push(fiber);
            eprintln!("T082 settled {id}");
            if id == "storage-domain" {
                assert!(
                    !root.runtime_snapshot().services().iter().any(|service| {
                        service.service() == "storageDomain" && service.visible()
                    })
                );
            }
        }
        while !root
            .runtime_snapshot()
            .services()
            .iter()
            .any(|service| service.service() == "storageDomain" && service.visible())
        {
            tokio::task::yield_now().await;
        }

        eprintln!("T082 storageDomain visible");

        // Dispose the consumer while its backend and storage hub are still live.
        handles[1].dispose().await.unwrap();
        eprintln!("T082 disposed storage-domain");
        handles[2].dispose().await.unwrap();
        handles[0].dispose().await.unwrap();
        executor.shutdown().await.unwrap();
    })
    .await
    .expect("storage-domain settlement and cleanup timed out");
}
