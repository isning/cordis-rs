
fn carrier_package(name: &str, origin: &str) -> PackageFixture {
    let root = fixture(name);
    let mut source = std::fs::read_to_string(root.join("index.js"))
        .unwrap()
        .replace(
            "__cordisT056AcceptanceOrigin()",
            &serde_json::to_string(origin).unwrap(),
        );
    if matches!(name, "open-body" | "open-fail") {
        // Own the locked reader in the generation's Effect. Deno can collect
        // the dependent fetch signal before the controller is aborted.
        source = source
            .replace(
                "apply() {",
                "apply(ctx) {
  function ownReader(body) {
    const reader = body.getReader();
    ctx.effect(() => () => reader.cancel());
    return reader;
  }",
            )
            .replace("response.body.getReader()", "ownReader(response.body)");
    }
    if name == "open-loop" {
        source = format!(
            "import {{writeFileSync}} from 'node:fs';
{source}"
        )
        .replace(
            "while (true)",
            "writeFileSync(new URL('./entered', import.meta.url), '');
  while (true)",
        );
    }
    let package = PackageFixture::new(
        &std::fs::read(root.join("package.json")).unwrap(),
        "index.js",
        source,
    );
    let undici = PackageFixture::new(
        br#"{"name":"undici","type":"module","exports":"./index.js"}"#,
        "index.js",
        include_bytes!("../../../fixtures/t056/undici-host.mjs"),
    );
    package.add_dependency("undici", &undici);
    package
}

async fn fetch_activity(executor: &V8ActorExecutor) -> [u64; 3] {
    fetch_activity_from(&executor.observe_runtime_resources().await.unwrap())
}

fn fetch_activity_from(ledger: &serde_json::Value) -> [u64; 3] {
    ["fetchBodies", "fetchReaders", "fetchRequests"].map(|key| {
        ledger[key]
            .as_u64()
            .unwrap_or_else(|| panic!("missing native {key}: {ledger}"))
    })
}

cordis_test! {
    timeout_ms = 60_000,
    async fn fetch_ledger_is_live_observable_and_generation_cleanup_is_exact() {
    let server = AcceptanceServer::start();
    let executor = compat_env_arc(domain(), V8EnvironmentProfile::WebT059);
    let base = ForeignPlugin::new("fixture/open-body", Arc::clone(&executor));
    let carrier_0 = carrier_package("open-body", &server.origin);
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain(), carrier_0.plugin()),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    assert_eq!(fetch_activity(&executor).await, [1, 1, 0]);
    fiber.restart().await.unwrap();
    assert_eq!(fetch_activity(&executor).await, [1, 1, 0]);
    fiber.dispose().await.unwrap();
    assert_eq!(fetch_activity(&executor).await, [0, 0, 0]);
    executor.release_owner_lease().await.unwrap();
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn activation_failure_and_actor_shutdown_cancel_open_fetch_resources() {
    let server = AcceptanceServer::start();
    let executor = compat_env_arc(domain(), V8EnvironmentProfile::WebT059);
    let fail_base = ForeignPlugin::new("fixture/open-fail", Arc::clone(&executor));
    let carrier_1 = carrier_package("open-fail", &server.origin);
    let fail_definition = Plugin::prepare(
        &fail_base,
        V8GuestConfig::package_module_plugin(domain(), carrier_1.plugin()),
    )
    .unwrap();
    let error = Context::new()
        .spawn(PreparedPlugin::from_input(fail_base, fail_definition))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("fail after carrier open"), "{error}");
    assert_eq!(fetch_activity(&executor).await, [0, 0, 0]);

    let carrier = carrier_package("open-body", &server.origin);
    let base = ForeignPlugin::new("fixture/open-body", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain(), carrier.plugin()),
    )
    .unwrap();
    let _fiber = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    assert_eq!(fetch_activity(&executor).await, [1, 1, 0]);
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(
        fetch_activity_from(terminal.terminal_domain_ledger()),
        [0, 0, 0]
    );
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn hard_interrupt_retires_the_fetch_owning_domain_with_zero_live_ledger() {
    let server = AcceptanceServer::start();
    let executor = compat_env_arc(domain(), V8EnvironmentProfile::WebT059);
    let base = ForeignPlugin::new("fixture/open-loop", Arc::clone(&executor));
    let carrier_3 = carrier_package("open-loop", &server.origin);
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain(), carrier_3.plugin()),
    )
    .unwrap();
    let marker = carrier_3.marker();
    let spawning = tokio::spawn({
        async move {
            Context::new()
                .spawn(PreparedPlugin::from_input(base, definition))
                .await
        }
    });
    runtime_packages::wait_for_marker(&marker).await;
    executor.interrupt().await.unwrap();
    let error = spawning.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("interrupted"), "{error}");
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(
        terminal.terminal(),
        cordis_js_exact_prototype::V8ActorTerminal::Interrupted
    );
    assert_eq!(
        fetch_activity_from(terminal.terminal_domain_ledger()),
        [0, 0, 0]
    );
}
}

cordis_test! {
    timeout_ms = 60_000,
async fn real_dsh_web_and_http_provider_activate_then_fetch_through_host_network() {
    let Some(raw_up) = std::env::var_os("CORDIS_T056_DSH_ROOT") else { return; };
    let server = AcceptanceServer::start();
    let upstream = PathBuf::from(raw_up);
    let package = |path: PathBuf| {
        let root = ModuleSpecifier::from_directory_path(path).unwrap();
        V8PackageModulePlugin::from_filesystem_package(root.to_string())
    };
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059)
                .with_host_modules(std::collections::BTreeMap::from([(
                    "@deepseek-ai/cordis".to_owned(),
                    ModuleSpecifier::parse("cordis:host").unwrap(),
                )])),
        )
        .unwrap(),
    );
    let prepare = |name: &str, package| {
        let base = ForeignPlugin::new(name, Arc::clone(&executor));
        let definition = Plugin::prepare(
            &base,
            V8GuestConfig::package_module_plugin(domain(), package),
        )
        .unwrap();
        let plugin = base.with_inject(definition.executor_definition().inject());
        PreparedPlugin::from_input(plugin, definition)
    };
    let root = Context::new();
    let web = root
        .spawn(prepare(
            "real/dsh-web",
            package(upstream.join("packages/web/web")),
        ))
        .await
        .unwrap();
    assert_eq!(web.state(), FiberState::Active);
    let fetch = root
        .spawn(prepare(
            "real/dsh-web-fetch-http",
            package(upstream.join("packages/web/web-fetch-http")),
        ))
        .await
        .unwrap();
    assert_eq!(fetch.state(), FiberState::Active);
    let caller_fixture = PackageFixture::new(
        include_bytes!("../../../fixtures/t056/caller/package.json"),
        "index.js",
        include_bytes!("../../../fixtures/t056/caller/index.js"),
    );
    let caller = root
        .spawn(prepare(
            "adapter/dsh-call",
            caller_fixture.plugin().with_config(serde_json::json!({
                "origin": server.origin,
            })),
        ))
        .await
        .unwrap();
    assert_eq!(caller.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["dshResult"]["body"]["content"],
        "cordis carrier"
    );
    assert_eq!(fetch_activity(&executor).await, [0, 0, 0]);
    caller.dispose().await.unwrap();
    fetch.dispose().await.unwrap();
    web.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
}

#[test]
fn evaluated_default_function_class_and_named_object_shapes_are_prepared() {
    const MANIFEST: &[u8] = br#"{"name":"shape","type":"module","exports":"./index.js"}"#;
    let executor =
        V8ActorExecutor::start_compatibility_domain(domain(), Default::default()).unwrap();
    let cases = [
        (
            "function",
            "export default (() => {})",
            V8ComponentShape::Function,
        ),
        (
            "class",
            "export default class WebRuntime {}",
            V8ComponentShape::Constructor,
        ),
        (
            "object",
            "export const name='web-fetch-http'; export const inject=[]; export const Config={}; export function apply() {}",
            V8ComponentShape::ObjectApply,
        ),
    ];
    for (label, source, expected) in cases {
        let plugin =
            V8PackageModulePlugin::new(format!("file:///shape-{label}/"), MANIFEST, source);
        let base = ForeignPlugin::new(format!("fixture/{label}"), Arc::new(executor.clone()));
        let definition = Plugin::prepare(
            &base,
            V8GuestConfig::package_module_plugin(domain(), plugin),
        )
        .unwrap();
        assert_eq!(
            definition.executor_definition().component_shape(),
            Some(expected)
        );
        assert_eq!(
            definition.executor_definition().has_component_config(),
            label == "object"
        );
    }
}

#[test]
fn package_preflight_prepares_component_metadata_without_running_config() {
    const MANIFEST: &[u8] = br#"{"name":"config-boundary","type":"module","exports":"./index.js"}"#;
    let executor =
        V8ActorExecutor::start_compatibility_domain(domain(), Default::default()).unwrap();
    let source = "export const name='config-boundary'; export const inject=[]; export function Config(){throw new Error('Config requires lifecycle Context')} export function apply(){}";
    let base = ForeignPlugin::new("fixture/config-boundary", Arc::new(executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::new("file:///config-boundary/", MANIFEST, source),
        ),
    )
    .expect("preflight only normalizes the component and discovers its Config contract");

    assert_eq!(
        definition.executor_definition().component_name(),
        Some("config-boundary")
    );
    assert_eq!(
        definition.executor_definition().component_shape(),
        Some(V8ComponentShape::ObjectApply)
    );
    assert!(definition.executor_definition().has_component_config());
}

#[test]
fn package_preflight_retains_required_inject_keys_with_undefined_values() {
    const MANIFEST: &[u8] = br#"{"name":"inject-key","type":"module","exports":"./index.js"}"#;
    let executor =
        V8ActorExecutor::start_compatibility_domain(domain(), Default::default()).unwrap();
    let source = "export default class InjectKey { static inject = { timer: undefined }; }";
    let base = ForeignPlugin::new("fixture/inject-key", Arc::new(executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::new("file:///inject-key/", MANIFEST, source),
        ),
    )
    .expect("undefined is the official required-dependency marker, not an absent key");

    assert_eq!(
        format!("{:?}", definition.executor_definition().inject()),
        r#"{"timer": false}"#,
    );
}

cordis_test! {
    timeout_ms = 60_000,
    async fn package_config_failure_is_classified_at_lifecycle_activation() {
    const MANIFEST: &[u8] = br#"{"name":"config-failure","type":"module","exports":"./index.js"}"#;
    let executor = compat_arc(domain());
    let source = "export const name='config-failure'; export const inject=[]; export const Config={'~standard':{version:1,vendor:'fixture',validate(){throw new Error('controlled lifecycle Config failure')}}}; export function apply(){}";
    let base = ForeignPlugin::new("fixture/config-failure", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::new("file:///config-failure/", MANIFEST, source),
        ),
    )
    .expect("component preparation must finish before lifecycle admission");

    let error = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .expect_err("Config must run and fail only after lifecycle admission");
    assert!(
        error
            .to_string()
            .contains("controlled lifecycle Config failure"),
        "{error}"
    );
    executor.release_owner_lease().await.unwrap();
}
}

cordis_test! {
    timeout_ms = 60_000,
    async fn class_and_method_inject_use_the_official_decorator_metadata_symbol() {
    let source = r#"
import { Inject, symbols } from 'cordis';
class Parent {}
Parent.inject = Object.assign(Object.create(null), { parent: true });
class Child extends Parent {}
Inject('classService', { mode: 'class' })(Child, { kind: 'class' });
function decoratedMethod() {}
let initializer;
Inject('methodService', { mode: 'method' })(decoratedMethod, {
  kind: 'method', addInitializer(callback) { initializer = callback; },
});
if (!Object.hasOwn(Child, 'inject')) throw new Error('class inject was not owned');
if (Object.getPrototypeOf(Child.inject) !== Parent.inject) throw new Error('class inject did not inherit');
if (Child.inject.classService.mode !== 'class') throw new Error('class inject config was lost');
if (!Child.inject[symbols.checkProto]) throw new Error('class inject prototype marker was lost');
if (decoratedMethod[symbols.decorator]?.inject?.methodService?.mode !== 'method') throw new Error('method inject did not use symbols.decorator');
if (decoratedMethod[symbols.metadata]?.inject?.methodService) throw new Error('method inject incorrectly used symbols.metadata');
if (typeof initializer !== 'function') throw new Error('method initializer was not registered');
export const name = 'inject-decorator-proof'; export const inject = [];
export function apply() { globalThis.__cordisPackageServiceProbe = () => ({ exact: true }); }
"#;
    let executor = compat_arc(domain());
    let base = ForeignPlugin::new("fixture/exact-inject-decorator", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::new(
                "file:///exact-inject-decorator/",
                br#"{"name":"exact-inject-decorator","type":"module","exports":"./index.js"}"#,
                source,
            ),
        ),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    assert_eq!(executor.snapshot().last_trace().unwrap()["exact"], true);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
}
