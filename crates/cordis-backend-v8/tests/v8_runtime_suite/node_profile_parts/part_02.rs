
cordis_test! {
    timeout_ms = 60_000,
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
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_backend_v8::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebCompat))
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
            serde_json::Map::new(),
        ),
    )
    .unwrap();
    let loader = context
        .spawn(PreparedPlugin::from_input(loader_plugin, loader_prepared))
        .await
        .unwrap();
    executor
        .call_service_json(&loader, "loader", "activateEnvironment", Vec::new())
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
        .call_service_json(&loader, "loader", "await", Vec::new())
        .await
        .unwrap();

    occurrence.restart().await.unwrap();
    executor
        .call_service_json(&loader, "loader", "await", Vec::new())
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
        "import 'cordis'; export const inject=['loader']; export async function apply(ctx){globalThis.__t071OldWaitOutcome=ctx.loader.await().then(()=>({settled:'resolved'}),error=>({settled:'rejected',message:error.message}));let release;const held=new Promise(resolve=>{release=resolve});globalThis.__t071ReleaseHeld=release;globalThis.__t071HeldEntered?.();await held}",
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
            )
            .with_loader_occurrence("held"),
        ),
    )
    .unwrap();
    let context_for_waiter = context.clone();
    let waiter_task = tokio::spawn(async move {
        context_for_waiter
            .spawn(PreparedPlugin::from_input(waiter_plugin, waiter_prepared))
            .await
    });

    let gate_root = FixtureRoot::new("loader-old-generation-gate");
    fs::write(
        gate_root.0.join("package.json"),
        r#"{"name":"t071-loader-gate","type":"module","exports":"./index.js"}"#,
    )
    .unwrap();
    fs::write(
        gate_root.0.join("index.js"),
        "import 'cordis'; export async function apply(){if(!globalThis.__t071ReleaseHeld){await new Promise(resolve=>{globalThis.__t071HeldEntered=resolve})}}",
    )
    .unwrap();
    let gate_plugin = ForeignPlugin::new("fixture/t071-loader-gate", executor.clone());
    let gate_prepared = Plugin::prepare(
        &gate_plugin,
        V8GuestConfig::package_module_plugin(
            domain.clone(),
            V8PackageModulePlugin::from_filesystem_package(
                ModuleSpecifier::from_directory_path(&gate_root.0)
                    .unwrap()
                    .to_string(),
            ),
        ),
    )
    .unwrap();
    let gate = context
        .spawn(PreparedPlugin::from_input(gate_plugin, gate_prepared))
        .await
        .unwrap();

    loader.restart().await.unwrap();
    executor
        .call_service_json(&loader, "loader", "activateEnvironment", Vec::new())
        .await
        .unwrap();
    executor
        .call_service_json(&loader, "loader", "await", Vec::new())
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
        "import 'cordis'; export const inject=['loader']; export function apply(ctx){globalThis.__t071ReleaseHeld?.();globalThis.__cordisPackageServiceProbe=async()=>({oldWaitOutcome:await globalThis.__t071OldWaitOutcome,rehydrated:[...ctx.loader.entries()].map(entry=>({id:entry.options.id,active:!!entry.fiber,config:entry.options.config}))})}",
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
    let waiter = waiter_task.await.unwrap().unwrap();
    inspector.dispose().await.unwrap();
    gate.dispose().await.unwrap();
    waiter.dispose().await.unwrap();
    occurrence.dispose().await.unwrap();
    loader.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn loader_await_registers_during_pending_then_settles_on_commit_and_abort() {
    let domain = V8CompatibilityDomainId::new("fixture/t071-loader-await-loop").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_backend_v8::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebCompat))
        .unwrap(),
    );
    let context = Context::new();
    let loader_plugin = ForeignPlugin::new("fixture/t071-loader-await-loop", executor.clone());
    let loader_prepared = Plugin::prepare(
        &loader_plugin,
        V8GuestConfig::loader_catalog_provider(domain.clone(), Vec::new(), serde_json::Map::new()),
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
        fs::write(
            root.0.join("index.js"),
            format!(
                "import 'cordis'; export const inject=['loader']; export async function apply(ctx){{let settled=false;const waiting=ctx.loader.await().then(()=>{{settled=true}});await Promise.resolve();await Promise.resolve();const registered=!settled;ctx.loader.activateEnvironment();globalThis.__t071ProbeState={{registered,waiting,isSettled:()=>settled}};{}}}",
                if completion == "abort" {
                    "throw new Error('intentional occurrence abort')"
                } else {
                    ""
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
                )
                .with_config(serde_json::json!({"completion": completion}))
                .with_loader_occurrence(format!("probe-{index}")),
            ),
        )
        .unwrap();
        let outcome = context
            .spawn(PreparedPlugin::from_input(plugin, prepared))
            .await;
        if completion == "commit" {
            assert!(outcome.is_ok(), "commit probe should activate");
        } else {
            assert!(outcome.is_err(), "abort probe should fail activation");
        }

        let verify_root = FixtureRoot::new(&format!("{completion}-verify"));
        fs::write(
            verify_root.0.join("package.json"),
            format!(r#"{{"name":"t071-{completion}-verify","type":"module","exports":"./index.js"}}"#),
        )
        .unwrap();
        fs::write(
            verify_root.0.join("index.js"),
            format!(
                "import 'cordis'; export function apply(){{globalThis.__cordisPackageServiceProbe=async()=>{{const state=globalThis.__t071ProbeState;await state.waiting;return {{completion:'{completion}',registered:state.registered,settled:state.isSettled()}}}}}}"
            ),
        )
        .unwrap();
        let verify_plugin = ForeignPlugin::new(
            format!("fixture/t071-{completion}-verify"),
            executor.clone(),
        );
        let verify_prepared = Plugin::prepare(
            &verify_plugin,
            V8GuestConfig::package_module_plugin(
                domain.clone(),
                V8PackageModulePlugin::from_filesystem_package(
                    ModuleSpecifier::from_directory_path(&verify_root.0)
                        .unwrap()
                        .to_string(),
                ),
            ),
        )
        .unwrap();
        let verifier = context
            .spawn(PreparedPlugin::from_input(verify_plugin, verify_prepared))
            .await
            .unwrap();
        let trace = executor.snapshot().last_trace().unwrap().clone();
        assert_eq!(trace["completion"], completion);
        assert_eq!(trace["registered"], true);
        assert_eq!(trace["settled"], true);
        verifier.dispose().await.unwrap();
        if let Ok(fiber) = outcome {
            fiber.dispose().await.unwrap();
        }
    }

    loader.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
}

cordis_test! {
    timeout_ms = 60_000,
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
    let domain = V8CompatibilityDomainId::new("fixture/dsh-prepared-boundary").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_backend_v8::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebCompat))
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/dsh-prepared-boundary", executor.clone());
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
}

cordis_test! {
    timeout_ms = 60_000,
    async fn official_resolver_selects_the_node_root_condition() {
    let root = FixtureRoot::new("node-root-condition");
    let manifest =
        br#"{"name":"t059-node-root","type":"module","exports":{".":{"node":"./node.js"}}}"#;
    let source = "import 'cordis'; export const name='t059-node-root'; export const inject=[]; export function apply(){globalThis.__cordisPackageServiceProbe=()=>({rootCondition:'node'})}";
    fs::write(root.0.join("package.json"), manifest).unwrap();
    fs::write(root.0.join("node.js"), source).unwrap();
    let root_url = ModuleSpecifier::from_directory_path(&root.0).unwrap();
    let domain = V8CompatibilityDomainId::new("fixture/dsh-node-root").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_backend_v8::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebCompat))
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/dsh-node-root", executor.clone());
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
}

cordis_test! {
    timeout_ms = 60_000,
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
    let domain = V8CompatibilityDomainId::new("fixture/dsh-exports").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_backend_v8::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebCompat))
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/dsh-exports", executor.clone());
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
}

cordis_test! {
    timeout_ms = 60_000,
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
    let domain = V8CompatibilityDomainId::new("fixture/dsh-missing").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(domain.clone(), cordis_backend_v8::V8CompatibilityDomainOptions::new().with_environment(V8EnvironmentProfile::WebCompat))
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/dsh-missing", executor.clone());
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
}

#[path = "../../node_profile_interrupt_parts/interrupt_retirement.rs"]
mod interrupt_retirement;
