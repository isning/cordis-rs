//! T059 official Node extension integration probes.

// This suite uses the shared marker waiter independently of the package builder.
#[allow(dead_code)]
#[path = "support/runtime_packages.rs"]
mod runtime_packages;

use deno_core::ModuleSpecifier;
use std::sync::Arc;
use std::{fs, path::PathBuf};

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    PackageInput, PreparedPackageGraph, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId,
    V8EnvironmentProfile, V8GuestConfig, V8LoaderCatalogEntry, V8PackageModulePlugin,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_uses_official_node_builtin_in_package_plugin() {
    let host_args = std::env::args().collect::<Vec<_>>();
    let host_executable = std::env::current_exe().unwrap();
    let root = FixtureRoot::new("host");
    let manifest = br#"{"name":"t059-path","type":"module","exports":"./index.js"}"#;
    let source = "import 'cordis'; import { join } from 'node:path'; import process from 'node:process'; import {readFile,writeFile} from 'node:fs/promises'; export const name='t059-path'; export const inject=[]; export async function apply() { const file=new URL('./fs-check.txt',import.meta.url); await writeFile(file,'host-ok'); const fsValue=await readFile(file,'utf8'); let missingCode; try {await readFile(new URL('./missing.txt',import.meta.url))} catch(error) {missingCode=error.code} globalThis.__cordisPackageServiceProbe=()=>({joined: join('a','b'),pid:process.pid,cwd:process.cwd(),platform:process.platform,argv:process.argv,argv0:process.argv0,denoArgs:Deno.args,execPath:process.execPath,env:process.env.PATH,globalSame:process===globalThis.process,fsValue,missingCode}) }";
    fs::write(root.0.join("package.json"), manifest).unwrap();
    fs::write(root.0.join("index.js"), source).unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/t059-path").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/t059-path", executor.clone());
    let prepared = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(
            domain.clone(),
            V8PackageModulePlugin::from_filesystem_package(root_url.to_string()),
        ),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(plugin, prepared))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace().unwrap()["joined"], "a/b");
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["pid"],
        std::process::id()
    );
    let trace = executor.snapshot().last_trace().unwrap().clone();
    assert_eq!(
        trace["cwd"],
        std::env::current_dir().unwrap().to_string_lossy().as_ref()
    );
    assert_eq!(trace["platform"], "linux");
    assert_eq!(trace["env"], std::env::var("PATH").unwrap());
    assert_eq!(trace["globalSame"], true);
    assert_eq!(trace["fsValue"], "host-ok");
    assert_eq!(trace["missingCode"], "ENOENT");
    assert_eq!(trace["argv"][0], host_executable.to_string_lossy().as_ref());
    assert_eq!(
        trace["argv"][1],
        std::env::current_dir()
            .unwrap()
            .join("$deno$node.mjs")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(trace["argv0"], host_args[0]);
    assert_eq!(trace["denoArgs"].as_array().unwrap()[..], host_args[1..]);
    assert_eq!(
        trace["execPath"],
        host_executable.to_string_lossy().as_ref()
    );
    assert_eq!(trace["argv"].as_array().unwrap()[2..], host_args[1..]);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

struct FixtureRoot(PathBuf);

impl FixtureRoot {
    fn new(label: &str) -> Self {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("t059-{label}-{:x}", u64::from_le_bytes(nonce)));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_package_activation_does_not_block_a_later_package() {
    let consumer_root = FixtureRoot::new("pending-consumer");
    fs::write(
        consumer_root.0.join("package.json"),
        r#"{"name":"t124-pending-consumer","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        consumer_root.0.join("index.js"),
        "import 'cordis'; import {writeFileSync} from 'node:fs'; export async function apply(){ const gate=(globalThis.__t124Gate ??= Promise.withResolvers()); const hold=setInterval(()=>{}, 60000); writeFileSync(new URL('./entered', import.meta.url), ''); try { await gate.promise; } finally { clearInterval(hold); } globalThis.__t124ConsumerApplied=(globalThis.__t124ConsumerApplied??0)+1 }",
    )
    .unwrap();
    let provider_root = FixtureRoot::new("later-provider");
    fs::write(
        provider_root.0.join("package.json"),
        r#"{"name":"t124-later-provider","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        provider_root.0.join("index.js"),
        "import 'cordis'; export function apply(){ globalThis.__t124ProviderApplied=(globalThis.__t124ProviderApplied??0)+1; (globalThis.__t124Gate ??= Promise.withResolvers()).resolve() }",
    )
    .unwrap();

    let domain = V8CompatibilityDomainId::new("fixture/t124-pending-graph").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let root = Context::new();
    let prepare = |name: &'static str, path: &std::path::Path| {
        let plugin = ForeignPlugin::new(name, executor.clone());
        let package = V8PackageModulePlugin::from_filesystem_package(
            ModuleSpecifier::from_directory_path(path)
                .unwrap()
                .to_string(),
        );
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(domain.clone(), package),
        )
        .unwrap();
        (plugin, definition)
    };
    let (consumer, consumer_definition) = prepare("t124/consumer", &consumer_root.0);
    let (provider, provider_definition) = prepare("t124/provider", &provider_root.0);
    let consumer_root_context = root.clone();
    let consumer_task = tokio::spawn(async move {
        consumer_root_context
            .spawn(PreparedPlugin::from_input(consumer, consumer_definition))
            .await
    });
    runtime_packages::wait_for_marker(&consumer_root.0.join("entered")).await;
    let provider_fiber = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        root.spawn(PreparedPlugin::from_input(provider, provider_definition)),
    )
    .await
    .expect("a pending package must not hold the actor command loop")
    .unwrap();
    let consumer_fiber = tokio::time::timeout(std::time::Duration::from_secs(10), consumer_task)
        .await
        .expect("the later package must release the original package")
        .unwrap()
        .unwrap();
    assert_eq!(provider_fiber.state(), FiberState::Active);
    assert_eq!(consumer_fiber.state(), FiberState::Active);
    cordis_core::__internal::dispose_fiber_graph(&root).await.unwrap();
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_retires_a_package_with_an_unsettled_apply() {
    let fixture = FixtureRoot::new("pending-retirement");
    fs::write(
        fixture.0.join("package.json"),
        r#"{"name":"t059-pending-retirement","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        fixture.0.join("index.js"),
        "import {writeFileSync} from 'node:fs'; export async function apply() { setInterval(() => {}, 60000); writeFileSync(new URL('./entered', import.meta.url), ''); await new Promise(() => {}); }",
    )
    .unwrap();

    let domain = V8CompatibilityDomainId::new("fixture/t059-pending-retirement").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let root = Context::new();
    let spawning = tokio::spawn({
        let root = root.clone();
        let plugin = ForeignPlugin::new("fixture/t059-pending-retirement", executor.clone());
        let package = V8PackageModulePlugin::from_filesystem_package(
            ModuleSpecifier::from_directory_path(&fixture.0)
                .unwrap()
                .to_string(),
        );
        let input = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(domain, package),
        )
        .unwrap();
        async move { root.spawn(PreparedPlugin::from_input(plugin, input)).await }
    });
    runtime_packages::wait_for_marker(&fixture.0.join("entered")).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), executor.shutdown())
        .await
        .expect("a pending package must release its exact generation during shutdown")
        .unwrap();
    assert!(spawning.await.unwrap().is_err());
    let snapshot = executor.snapshot();
    assert_eq!(snapshot.terminal(), V8ActorTerminal::Closed);
    assert_eq!(snapshot.live_instances(), 0);
    assert_eq!(snapshot.terminal_domain_ledger()["environmentTimers"], 0);
    assert_eq!(snapshot.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_package_settlement_keeps_failure_on_its_exact_generation() {
    let failing_root = FixtureRoot::new("pending-failure");
    fs::write(
        failing_root.0.join("package.json"),
        r#"{"name":"t124-pending-failure","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        failing_root.0.join("index.js"),
        "import 'cordis'; import {writeFileSync} from 'node:fs'; export async function apply(){ const gate=(globalThis.__t124FailureGate ??= Promise.withResolvers()); writeFileSync(new URL('./entered', import.meta.url), ''); await gate.promise; throw new Error('t124 exact pending failure') }",
    )
    .unwrap();
    let healthy_root = FixtureRoot::new("failure-releaser");
    fs::write(
        healthy_root.0.join("package.json"),
        r#"{"name":"t124-failure-releaser","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        healthy_root.0.join("index.js"),
        "import 'cordis'; export function apply(){ (globalThis.__t124FailureGate ??= Promise.withResolvers()).resolve() }",
    )
    .unwrap();

    let domain = V8CompatibilityDomainId::new("fixture/t124-diagnostic-isolation").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let root = Context::new();
    let prepare = |name: &'static str, path: &std::path::Path| {
        let plugin = ForeignPlugin::new(name, executor.clone());
        let package = V8PackageModulePlugin::from_filesystem_package(
            ModuleSpecifier::from_directory_path(path)
                .unwrap()
                .to_string(),
        );
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(domain.clone(), package),
        )
        .unwrap();
        (plugin, definition)
    };
    let (failing, failing_definition) = prepare("t124/failing", &failing_root.0);
    let (healthy, healthy_definition) = prepare("t124/healthy", &healthy_root.0);
    let failing_root_context = root.clone();
    let failing_task = tokio::spawn(async move {
        failing_root_context
            .spawn(PreparedPlugin::from_input(failing, failing_definition))
            .await
    });
    runtime_packages::wait_for_marker(&failing_root.0.join("entered")).await;
    let healthy_fiber = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        root.spawn(PreparedPlugin::from_input(healthy, healthy_definition)),
    )
    .await
    .expect("the healthy concurrent generation settles")
    .unwrap();
    assert_eq!(healthy_fiber.state(), FiberState::Active);
    let failure = tokio::time::timeout(std::time::Duration::from_secs(10), failing_task)
        .await
        .expect("the failed generation settles independently")
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(failure.contains("t124 exact pending failure"), "{failure}");
    assert!(executor.snapshot().host_diagnostics().is_empty());
    cordis_core::__internal::dispose_fiber_graph(&root).await.unwrap();
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_module_plugin_passes_generic_config_through_component_config() {
    let root = FixtureRoot::new("config");
    fs::write(
        root.0.join("package.json"),
        r#"{"name":"t060-config","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        root.0.join("index.js"),
        "import 'cordis'; export const name='t060-config'; export const inject=[]; export const Config={'~standard':{version:1,vendor:'t059',validate(value){return value.answer===42?{value:Object.freeze({answer:value.answer})}:{issues:[{message:'expected answer 42',path:['answer']}]}}}}; export function apply(_ctx, config){globalThis.__cordisPackageServiceProbe=()=>({answer:config.answer})}",
    )
    .unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/t060-config").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/t060-config", executor.clone());
    let package = V8PackageModulePlugin::from_filesystem_package(root_url.to_string())
        .with_config(serde_json::json!({"answer": 42}));
    let prepared = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(domain, package),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(plugin, prepared))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().last_trace().unwrap()["answer"], 42);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_config_issues_keep_official_validation_error_branding() {
    let root = FixtureRoot::new("config-issues");
    fs::write(
        root.0.join("package.json"),
        r#"{"name":"t071-config-issues","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        root.0.join("index.js"),
        "import 'cordis'; export const Config={'~standard':{version:1,vendor:'t071',validate(){return {issues:[{message:'expected answer 42',path:['answer']}]}}}}; export function apply(){throw new Error('callback must not run')}",
    )
    .unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/t071-config-issues").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/t071-config-issues", executor.clone());
    let package = V8PackageModulePlugin::from_filesystem_package(root_url.to_string())
        .with_config(serde_json::json!({"answer": 41}));
    let prepared = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(domain, package),
    )
    .unwrap();
    let error = Context::new()
        .spawn(PreparedPlugin::from_input(plugin, prepared))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("ValidationError: invalid config:"),
        "{error}"
    );
    assert!(error.contains("expected answer 42 (at answer)"), "{error}");
    assert!(!error.contains("callback must not run"), "{error}");
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_config_matches_pinned_falsy_and_then_presence_semantics() {
    for (label, config_source, succeeds) in [
        ("falsy", "export const Config=0;", true),
        (
            "then-present",
            "export const Config={'~standard':{version:1,vendor:'t071',validate(value){return {then:0,value}}}};",
            false,
        ),
    ] {
        let root = FixtureRoot::new(label);
        fs::write(
            root.0.join("package.json"),
            format!(r#"{{"name":"t071-{label}","type":"module","exports":"./index.js"}}"#),
        )
        .unwrap();
        fs::write(
            root.0.join("index.js"),
            format!("import 'cordis'; {config_source} export function apply(_ctx,config){{globalThis.__cordisPackageServiceProbe=()=>({{config}})}}"),
        )
        .unwrap();
        let domain = V8CompatibilityDomainId::new(format!("fixture/t071-{label}")).unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain_with_environment(
                domain.clone(),
                V8EnvironmentProfile::WebT059,
            )
            .unwrap(),
        );
        let plugin = ForeignPlugin::new(format!("fixture/t071-{label}"), executor.clone());
        let prepared = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(
                domain,
                V8PackageModulePlugin::from_filesystem_package(
                    ModuleSpecifier::from_directory_path(&root.0)
                        .unwrap()
                        .to_string(),
                )
                .with_config(serde_json::json!({"value": label})),
            ),
        )
        .unwrap();
        let outcome = Context::new()
            .spawn(PreparedPlugin::from_input(plugin, prepared))
            .await;
        if succeeds {
            let fiber = outcome.unwrap();
            assert_eq!(
                executor.snapshot().last_trace().unwrap()["config"]["value"],
                label
            );
            fiber.dispose().await.unwrap();
        } else {
            let error = outcome.unwrap_err().to_string();
            assert!(
                error.contains("Async config validation is not supported"),
                "{error}"
            );
        }
        executor.release_owner_lease().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_callback_preserves_absent_and_explicit_null_config() {
    let root = FixtureRoot::new("config-presence");
    fs::write(
        root.0.join("package.json"),
        r#"{"name":"t071-config-presence","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        root.0.join("index.js"),
        "import 'cordis'; export const name='t071-config-presence'; export function apply(_ctx, config){globalThis.__cordisPackageServiceProbe=()=>({argumentsLength:arguments.length,undefinedConfig:config===undefined,nullConfig:config===null})}",
    )
    .unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/t071-config-presence").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let context = Context::new();

    for (label, config) in [("absent", None), ("null", Some(serde_json::Value::Null))] {
        let plugin = ForeignPlugin::new(format!("fixture/t071-{label}"), executor.clone());
        let package = V8PackageModulePlugin::from_filesystem_package(root_url.to_string())
            .with_optional_config(config.clone());
        let prepared = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(domain.clone(), package),
        )
        .unwrap();
        let fiber = context
            .spawn(PreparedPlugin::from_input(plugin, prepared))
            .await
            .unwrap();
        let trace = executor.snapshot().last_trace().unwrap().clone();
        assert_eq!(trace["argumentsLength"], 2);
        assert_eq!(trace["undefinedConfig"], config.is_none());
        assert_eq!(trace["nullConfig"], config == Some(serde_json::Value::Null));
        fiber.dispose().await.unwrap();
    }
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loader_await_tracks_reload_replacement_and_generation_cleanup() {
    let root = FixtureRoot::new("loader-settlement");
    fs::write(
        root.0.join("package.json"),
        r#"{"name":"t071-loader-settlement","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        root.0.join("index.js"),
        "import 'cordis'; export const name='t071-loader-settlement'; export function apply(){}",
    )
    .unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let module_url = ModuleSpecifier::from_file_path(root.0.join("index.js"))
        .unwrap()
        .to_string();
    let domain = V8CompatibilityDomainId::new("fixture/t071-loader-settlement").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let context = Context::new();
    let loader_plugin = ForeignPlugin::new("fixture/t071-loader", executor.clone());
    let loader_prepared = Plugin::prepare(
        &loader_plugin,
        V8GuestConfig::loader_catalog_provider(
            domain.clone(),
            vec![
                V8LoaderCatalogEntry::new(
                    "t071-loader-settlement",
                    root_url.to_string(),
                    module_url,
                )
                .with_id("probe"),
            ],
        ),
    )
    .unwrap();
    let loader = context
        .spawn(PreparedPlugin::from_input(loader_plugin, loader_prepared))
        .await
        .unwrap();
    executor
        .call_service_json(&loader, "loader", "activateEnvironment")
        .await
        .unwrap();

    let occurrence_plugin = ForeignPlugin::new("fixture/t071-occurrence", executor.clone());
    let occurrence_prepared = Plugin::prepare(
        &occurrence_plugin,
        V8GuestConfig::package_module_plugin(
            domain.clone(),
            V8PackageModulePlugin::from_filesystem_package(root_url.to_string())
                .with_config(serde_json::json!({"marker": "retained"}))
                .with_loader_occurrence("probe"),
        ),
    )
    .unwrap();
    let occurrence = context
        .spawn(PreparedPlugin::from_input(
            occurrence_plugin,
            occurrence_prepared,
        ))
        .await
        .unwrap();
    executor
        .call_service_json(&loader, "loader", "await")
        .await
        .unwrap();

    occurrence.restart().await.unwrap();
    executor
        .call_service_json(&loader, "loader", "await")
        .await
        .unwrap();
    assert_eq!(occurrence.state(), FiberState::Active);

    let waiter_root = FixtureRoot::new("loader-old-generation-waiter");
    fs::write(
        waiter_root.0.join("package.json"),
        r#"{"name":"t071-loader-waiter","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        waiter_root.0.join("index.js"),
        "import 'cordis'; export const inject=['loader']; export function apply(ctx){const instance=999999n;globalThis.__cordisLoaderOccurrenceBegin('held',Object.freeze({instance,ctx,options:Object.freeze({id:'held'})}));globalThis.__t071OldWaitOutcome=ctx.loader.await().then(()=>({settled:'resolved'}),error=>({settled:'rejected',message:error.message}))}",
    )
    .unwrap();
    let waiter_plugin = ForeignPlugin::new("fixture/t071-loader-waiter", executor.clone());
    let waiter_prepared = Plugin::prepare(
        &waiter_plugin,
        V8GuestConfig::package_module_plugin(
            domain.clone(),
            V8PackageModulePlugin::from_filesystem_package(
                ModuleSpecifier::from_directory_path(&waiter_root.0)
                    .unwrap()
                    .to_string(),
            ),
        ),
    )
    .unwrap();
    let waiter = context
        .spawn(PreparedPlugin::from_input(waiter_plugin, waiter_prepared))
        .await
        .unwrap();

    loader.restart().await.unwrap();
    executor
        .call_service_json(&loader, "loader", "activateEnvironment")
        .await
        .unwrap();
    executor
        .call_service_json(&loader, "loader", "await")
        .await
        .unwrap();
    let inspector_root = FixtureRoot::new("loader-rehydration-inspector");
    fs::write(
        inspector_root.0.join("package.json"),
        r#"{"name":"t071-loader-inspector","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        inspector_root.0.join("index.js"),
        "import 'cordis'; export const inject=['loader']; export function apply(ctx){globalThis.__cordisPackageServiceProbe=async()=>({oldWaitOutcome:await globalThis.__t071OldWaitOutcome,rehydrated:[...ctx.loader.entries()].map(entry=>({id:entry.options.id,active:!!entry.fiber,config:entry.options.config}))})}",
    )
    .unwrap();
    let inspector_plugin = ForeignPlugin::new("fixture/t071-loader-inspector", executor.clone());
    let inspector_prepared = Plugin::prepare(
        &inspector_plugin,
        V8GuestConfig::package_module_plugin(
            domain,
            V8PackageModulePlugin::from_filesystem_package(
                ModuleSpecifier::from_directory_path(&inspector_root.0)
                    .unwrap()
                    .to_string(),
            ),
        ),
    )
    .unwrap();
    let inspector = context
        .spawn(PreparedPlugin::from_input(
            inspector_plugin,
            inspector_prepared,
        ))
        .await
        .unwrap();
    let rehydrated = executor.snapshot().last_trace().unwrap().clone();
    assert_eq!(
        rehydrated["rehydrated"],
        serde_json::json!([{"id": "probe", "active": true, "config": {"marker": "retained"}}]),
        "replacement Loader must project the still-live occurrence exactly once"
    );
    assert_eq!(rehydrated["oldWaitOutcome"]["settled"], "rejected");
    assert!(
        rehydrated["oldWaitOutcome"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("disposed"))
    );
    inspector.dispose().await.unwrap();
    waiter.dispose().await.unwrap();
    occurrence.dispose().await.unwrap();
    loader.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loader_await_registers_during_pending_then_settles_on_commit_and_abort() {
    let domain = V8CompatibilityDomainId::new("fixture/t071-loader-await-loop").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let context = Context::new();
    let loader_plugin = ForeignPlugin::new("fixture/t071-loader-await-loop", executor.clone());
    let loader_prepared = Plugin::prepare(
        &loader_plugin,
        V8GuestConfig::loader_catalog_provider(domain.clone(), Vec::new()),
    )
    .unwrap();
    let loader = context
        .spawn(PreparedPlugin::from_input(loader_plugin, loader_prepared))
        .await
        .unwrap();

    for (index, completion) in ["commit", "abort"].into_iter().enumerate() {
        let root = FixtureRoot::new(completion);
        fs::write(
            root.0.join("package.json"),
            format!(r#"{{"name":"t071-{completion}","type":"module","exports":"./index.js"}}"#),
        )
        .unwrap();
        let occurrence = 700_000 + index;
        fs::write(
            root.0.join("index.js"),
            format!(
                "import 'cordis'; export const inject=['loader']; export async function apply(ctx){{const occurrence=BigInt({occurrence});const id='probe-'+{index};globalThis.__cordisLoaderOccurrenceBegin(id,Object.freeze({{instance:occurrence,ctx,options:Object.freeze({{id}})}}));let settled=false;const waiting=ctx.loader.await().then(()=>{{settled=true}});await Promise.resolve();await Promise.resolve();const registered=!settled;ctx.loader.activateEnvironment();{};await waiting;globalThis.__cordisLoaderOccurrenceRemove(occurrence);globalThis.__cordisPackageServiceProbe=()=>({{completion:'{completion}',registered,settled}})}}",
                if completion == "commit" {
                    format!("globalThis.__cordisLoaderOccurrenceCommit('probe-'+{index},Object.freeze({{instance:occurrence,ctx,options:Object.freeze({{id:'probe-'+{index},config:Object.freeze({{completion:'commit'}})}})}}))")
                } else {
                    "globalThis.__cordisLoaderOccurrenceAbort(occurrence)".to_owned()
                }
            ),
        )
        .unwrap();
        let plugin = ForeignPlugin::new(format!("fixture/t071-{completion}"), executor.clone());
        let prepared = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(
                domain.clone(),
                V8PackageModulePlugin::from_filesystem_package(
                    ModuleSpecifier::from_directory_path(&root.0)
                        .unwrap()
                        .to_string(),
                ),
            ),
        )
        .unwrap();
        let fiber = context
            .spawn(PreparedPlugin::from_input(plugin, prepared))
            .await
            .unwrap();
        let trace = executor.snapshot().last_trace().unwrap().clone();
        assert_eq!(trace["completion"], completion);
        assert_eq!(trace["registered"], true);
        assert_eq!(trace["settled"], true);
        fiber.dispose().await.unwrap();
    }

    loader.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_profile_does_not_reinterpret_a_prepared_graph_as_disk_content() {
    let root = FixtureRoot::new("prepared-graph-boundary");
    fs::write(
        root.0.join("package.json"),
        r#"{"name":"t059-prepared","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        root.0.join("index.js"),
        "import 'cordis'; export const name='prepared'; export const inject=[]; export function apply(){}",
    )
    .unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let graph =
        PreparedPackageGraph::prepare("t059-prepared", [PackageInput::new(&root.0, root_url)], [])
            .unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/t059-prepared-boundary").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/t059-prepared-boundary", executor.clone());
    let error = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(
            domain,
            V8PackageModulePlugin::from_prepared_graph(graph),
        ),
    )
    .err()
    .expect("prepared graph must not be reinterpreted as filesystem content")
    .to_string();
    assert!(error.contains("filesystem package root"), "{error}");
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_resolver_selects_the_node_root_condition() {
    let root = FixtureRoot::new("node-root-condition");
    let manifest =
        br#"{"name":"t059-node-root","type":"module","exports":{".":{"node":"./node.js"}}}"#;
    let source = "import 'cordis'; export const name='t059-node-root'; export const inject=[]; export function apply(){globalThis.__cordisPackageServiceProbe=()=>({rootCondition:'node'})}";
    fs::write(root.0.join("package.json"), manifest).unwrap();
    fs::write(root.0.join("node.js"), source).unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/t059-node-root").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/t059-node-root", executor.clone());
    let prepared = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(
            domain,
            V8PackageModulePlugin::from_filesystem_package(root_url.to_string()),
        ),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(plugin, prepared))
        .await
        .unwrap();
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["rootCondition"],
        "node"
    );
    fiber.dispose().await.unwrap();
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_resolver_selects_import_exports_and_relative_modules() {
    let root = FixtureRoot::new("exports");
    let dependency = root.0.join("node_modules/dual-pkg");
    fs::create_dir_all(&dependency).unwrap();
    fs::write(dependency.join("package.json"), r#"{"name":"dual-pkg","type":"module","exports":{".":{"import":"./esm.js","require":"./cjs.cjs"}}}"#).unwrap();
    fs::write(dependency.join("esm.js"), "export const mode = 'import';").unwrap();
    fs::write(
        dependency.join("cjs.cjs"),
        "module.exports = { mode: 'require' };",
    )
    .unwrap();
    fs::write(root.0.join("relative.js"), "export const relative = 59;").unwrap();
    fs::write(
        root.0.join("common.cjs"),
        "module.exports = { fromCjs: 59 };",
    )
    .unwrap();
    fs::write(root.0.join("data.json"), r#"{"answer":59}"#).unwrap();
    let manifest = br#"{"name":"t059-app","type":"module","exports":"./index.js"}"#;
    let source = "import 'cordis'; import {mode} from 'dual-pkg'; import {relative} from './relative.js'; import cjsDefault from './common.cjs'; import {createRequire} from 'node:module'; const require=createRequire(import.meta.url); export const name='t059-exports'; export const inject=[]; export function apply(){globalThis.__cordisPackageServiceProbe=()=>({mode,relative,required:require('dual-pkg').mode,json:require('./data.json').answer,cjsImport:cjsDefault.fromCjs})}";
    fs::write(root.0.join("package.json"), manifest).unwrap();
    fs::write(root.0.join("index.js"), source).unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/t059-exports").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/t059-exports", executor.clone());
    let prepared = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(
            domain,
            V8PackageModulePlugin::from_filesystem_package(root_url.to_string()),
        ),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(plugin, prepared))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace().unwrap()["mode"], "import");
    assert_eq!(executor.snapshot().last_trace().unwrap()["relative"], 59);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["required"],
        "require"
    );
    assert_eq!(executor.snapshot().last_trace().unwrap()["json"], 59);
    assert_eq!(executor.snapshot().last_trace().unwrap()["cjsImport"], 59);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_host_module_reports_original_node_resolution_error() {
    let root = FixtureRoot::new("missing");
    let source = "import './absent.js'; export const name='missing'; export const inject=[]; export function apply() {}";
    fs::write(
        root.0.join("package.json"),
        br#"{"name":"t059-missing","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(root.0.join("index.js"), source).unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/t059-missing").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/t059-missing", executor.clone());
    let error = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(
            domain,
            V8PackageModulePlugin::from_filesystem_package(root_url.to_string()),
        ),
    )
    .err()
    .expect("missing module must fail preparation")
    .to_string();
    assert!(error.contains("ERR_MODULE_NOT_FOUND"), "{error}");
    assert!(error.contains("absent.js"), "{error}");
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_profile_hard_interrupt_retires_the_actor() {
    assert_node_profile_interrupt_retires(
        "import {writeFileSync} from 'node:fs'; export function apply() { setTimeout(() => {}, 2147483647).unref(); writeFileSync(new URL('./entered', import.meta.url), ''); while (true) {} }",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_profile_can_interrupt_a_running_package_continuation() {
    assert_node_profile_interrupt_retires(
        "import {writeFileSync} from 'node:fs'; export async function apply() { await new Promise(resolve => setTimeout(resolve, 20)); writeFileSync(new URL('./entered', import.meta.url), ''); while (true) {} }",
    )
    .await;
}

async fn assert_node_profile_interrupt_retires(source: &str) {
    let domain = V8CompatibilityDomainId::new("fixture/t059-interrupt").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )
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
