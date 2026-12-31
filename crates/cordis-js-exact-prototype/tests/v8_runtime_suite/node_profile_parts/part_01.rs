use crate::harness::{self, cordis_test};
// This suite uses the shared marker waiter independently of the package builder.
use crate::runtime_packages;

use deno_core::ModuleSpecifier;
use std::sync::Arc;
use std::{fs, path::PathBuf};

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    PackageInput, PreparedPackageGraph, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId,
    V8EnvironmentProfile, V8GuestConfig, V8LoaderCatalogEntry, V8PackageModulePlugin,
};

cordis_test! {
    timeout_ms = 60_000,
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
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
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

cordis_test! {
    timeout_ms = 60_000,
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
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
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
    cordis_core::__internal::dispose_fiber_graph(&root)
        .await
        .unwrap();
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
}
}

cordis_test! {
    timeout_ms = 60_000,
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
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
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
}

cordis_test! {
    timeout_ms = 60_000,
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
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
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
    cordis_core::__internal::dispose_fiber_graph(&root)
        .await
        .unwrap();
    executor.shutdown().await.unwrap();
}
}

cordis_test! {
    timeout_ms = 60_000,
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
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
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
}

cordis_test! {
    timeout_ms = 60_000,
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
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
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
}

cordis_test! {
    timeout_ms = 60_000,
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
            V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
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
}

cordis_test! {
    timeout_ms = 60_000,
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
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_js_exact_prototype::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebT059))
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
}
