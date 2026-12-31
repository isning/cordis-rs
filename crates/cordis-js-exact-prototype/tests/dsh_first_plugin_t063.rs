//! T063 first unchanged DSH Host Plugin activation acceptance.

use std::{path::PathBuf, sync::Arc};

use cordis_core::{Context, FiberState};
use cordis_js_exact_prototype::{
    DshWebComposition, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId,
    V8EnvironmentProfile,
};
use cordis_loader::plan::InjectEntry;
use cordis_package::{TargetPhase, TargetTerminalState};

const INVENTORY: &[u8] = include_bytes!("../../../docs/research/cordis-rs/dsh-web-inventory.json");

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires the unchanged pinned DSH checkout"]
async fn first_enabled_unchanged_host_plugin_becomes_active_in_rust_runtime() {
    let upstream =
        PathBuf::from(std::env::var_os("CORDIS_T063_DSH_ROOT").expect("CORDIS_T063_DSH_ROOT"));
    let domain = V8CompatibilityDomainId::new("acceptance/t063-first-dsh-plugin").unwrap();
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
                ),
        )
        .unwrap(),
    );
    let composition =
        DshWebComposition::prepare(&upstream, INVENTORY, domain, Arc::clone(&executor)).unwrap();
    let row = composition
        .rows()
        .iter()
        .find(|row| row.enablement() == "enabled")
        .expect("fixed composition has an enabled Host Plugin");
    assert_eq!(row.id(), "timer");
    assert_eq!(row.package(), "@deepseek-ai/cordis-plugin-timer");
    let inject = row
        .row_inject()
        .iter()
        .cloned()
        .map(InjectEntry::Required)
        .collect::<Vec<_>>();
    let prepared = composition
        .catalog()
        .prepare_optional_occurrence(row.id(), row.config(), &inject)
        .expect("T063 stage occurrence-preparation")
        .expect("T063 exact catalog binding");

    let root = Context::new();
    let fiber = root
        .spawn(prepared)
        .await
        .expect("T063 stage lifecycle-activation");
    assert_eq!(fiber.state(), FiberState::Active);
    assert!(root.runtime_snapshot().services().iter().any(|service| {
        service.service() == "timer" && *service.provider() == fiber.id() && service.visible()
    }));

    fiber.dispose().await.unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert!(
        !root
            .runtime_snapshot()
            .services()
            .iter()
            .any(|service| service.service() == "timer")
    );
    drop(composition);
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires the unchanged pinned DSH checkout"]
async fn changed_occurrence_inject_is_retained_as_a_pre_lifecycle_failure() {
    let upstream =
        PathBuf::from(std::env::var_os("CORDIS_T063_DSH_ROOT").expect("CORDIS_T063_DSH_ROOT"));
    let domain = V8CompatibilityDomainId::new("acceptance/t063-missing-host-module").unwrap();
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
                ),
        )
        .unwrap(),
    );
    let composition =
        DshWebComposition::prepare(&upstream, INVENTORY, domain, Arc::clone(&executor)).unwrap();
    let row = composition
        .rows()
        .iter()
        .find(|row| row.id() == "timer")
        .unwrap();
    let failure = match composition.catalog().prepare_occurrence(
        row.id(),
        &serde_json::json!({"changed": true}),
        &[InjectEntry::Required("not-the-recorded-inject".to_owned())],
    ) {
        Err(failure) => failure,
        Ok(_) => panic!("changed occurrence metadata must fail before lifecycle admission"),
    };
    assert_eq!(row.package(), "@deepseek-ai/cordis-plugin-timer");
    assert_eq!(failure.phase(), TargetPhase::OccurrenceInject);
    assert_eq!(failure.terminal_state(), TargetTerminalState::Failed);
    assert!(
        failure
            .diagnostic()
            .contains("package `@deepseek-ai/cordis-plugin-timer` row `timer`")
    );
    assert!(
        failure
            .diagnostic()
            .contains("recorded Loader occurrence inject metadata")
    );

    drop(composition);
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
