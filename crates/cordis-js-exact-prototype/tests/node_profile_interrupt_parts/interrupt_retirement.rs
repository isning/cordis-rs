use std::fs;
use std::sync::Arc;

use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8EnvironmentProfile, V8GuestConfig,
    V8PackageModulePlugin,
};
use deno_core::ModuleSpecifier;

use super::{FixtureRoot, runtime_packages};
use crate::harness::{self, cordis_test};

cordis_test!(
    timeout_ms = 60_000,
    async fn node_profile_hard_interrupt_retires_the_actor() {
        assert_node_profile_interrupt_retires(
            "import {writeFileSync} from 'node:fs'; export function apply() { setTimeout(() => {}, 2147483647).unref(); writeFileSync(new URL('./entered', import.meta.url), ''); while (true) {} }",
        )
        .await;
    }
);

cordis_test!(
    timeout_ms = 60_000,
    async fn node_profile_can_interrupt_a_running_package_continuation() {
        assert_node_profile_interrupt_retires(
            "import {writeFileSync} from 'node:fs'; export async function apply() { await new Promise(resolve => setTimeout(resolve, 20)); writeFileSync(new URL('./entered', import.meta.url), ''); while (true) {} }",
        )
        .await;
    }
);

async fn assert_node_profile_interrupt_retires(source: &str) {
    let domain = V8CompatibilityDomainId::new("fixture/t059-interrupt").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
        .unwrap(),
    );
    let fixture = FixtureRoot::new("interrupt");
    fs::write(
        fixture.0.join("package.json"),
        r#"{"name":"t059-interrupt","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(fixture.0.join("index.js"), source).unwrap();
    let package = V8PackageModulePlugin::from_filesystem_package(
        ModuleSpecifier::from_directory_path(&fixture.0)
            .unwrap()
            .to_string(),
    );
    let marker = fixture.0.join("entered");
    let root = Context::new();
    let spawning = tokio::spawn({
        let root = root.clone();
        let executor = executor.clone();
        async move {
            let plugin = ForeignPlugin::new("fixture/t059-interrupt", executor);
            let input = Plugin::prepare(
                &plugin,
                V8GuestConfig::package_module_plugin(domain, package),
            )
            .unwrap();
            root.spawn(PreparedPlugin::from_input(plugin, input)).await
        }
    });
    runtime_packages::wait_for_marker(&marker).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), executor.interrupt())
        .await
        .expect("the interrupted package must release its exact generation")
        .unwrap();
    let error = spawning.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("interrupted"), "{error}");
    executor.shutdown().await.unwrap();
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(snapshot.live_instances(), 0);
    assert!(snapshot.terminal_domain_ledger()["environmentTimers"].is_null());
    assert_eq!(snapshot.live_isolate_handles(), 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}
