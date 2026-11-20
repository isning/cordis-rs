//! T056 prepared package graph and evaluated component acceptance.

#[path = "support/runtime_packages.rs"]
mod runtime_packages;
use runtime_packages::PackageFixture;

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    PackageInput, PreparedPackageGraph, V8ActorExecutor, V8CompatibilityDomainId, V8ComponentShape,
    V8EnvironmentProfile, V8GuestConfig, V8PackageModulePlugin,
};
use deno_core::ModuleSpecifier;
use parking_lot::{Mutex, MutexGuard};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

struct AcceptanceServer {
    _serial: MutexGuard<'static, ()>,
    origin: String,
    shutdown: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl AcceptanceServer {
    fn start() -> Self {
        static SERIAL: Mutex<()> = Mutex::new(());
        let serial = SERIAL.lock();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let (shutdown, shutdown_rx) = mpsc::channel();
        let server_thread = thread::spawn(move || {
            'server: loop {
                if shutdown_rx.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut bytes = Vec::new();
                        let mut buffer = [0; 4096];
                        loop {
                            let count = stream.read(&mut buffer).unwrap_or(0);
                            bytes.extend_from_slice(&buffer[..count]);
                            let Some(end) = bytes
                                .windows(4)
                                .position(|value| value == b"\r\n\r\n")
                                .map(|value| value + 4)
                            else {
                                if count == 0 {
                                    continue 'server;
                                } else {
                                    continue;
                                }
                            };
                            let headers = String::from_utf8_lossy(&bytes[..end]);
                            let length = headers
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length: "))
                                .and_then(|value| value.parse::<usize>().ok())
                                .unwrap_or(0);
                            if bytes.len() >= end + length {
                                break;
                            }
                        }
                        let text = String::from_utf8_lossy(&bytes);
                        let first = text.lines().next().unwrap_or_default();
                        let method = first.split_whitespace().next().unwrap_or_default();
                        let path = first.split_whitespace().nth(1).unwrap_or_default();
                        let header = text
                            .lines()
                            .find_map(|line| line.strip_prefix("x-cordis-test: "))
                            .unwrap_or_default();
                        let body = text.split("\r\n\r\n").nth(1).unwrap_or_default();
                        let headers = format!(
                            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ncontent-type: text/plain\r\nx-request-method: {method}\r\nx-request-header: {header}\r\nx-request-body: {body}\r\nconnection: close\r\n\r\n"
                        );
                        stream.write_all(headers.as_bytes()).unwrap();
                        if path == "/delayed-first" {
                            thread::sleep(Duration::from_millis(100));
                        }
                        stream.write_all(b"7\r\ncordis \r\n").unwrap();
                        stream.flush().unwrap();
                        if path == "/source-error" {
                            continue 'server;
                        }
                        if path == "/slow" {
                            thread::sleep(Duration::from_millis(200));
                        }
                        stream.write_all(b"7\r\ncarrier\r\n0\r\n\r\n").ok();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("acceptance server failed: {error}"),
                }
            }
        });
        Self {
            _serial: serial,
            origin,
            shutdown,
            thread: Some(server_thread),
        }
    }
}

impl Drop for AcceptanceServer {
    fn drop(&mut self) {
        let _ = self.shutdown.send(());
        self.thread.take().unwrap().join().unwrap();
    }
}

fn real_dsh_graph(entry: &str) -> PreparedPackageGraph {
    let root = PathBuf::from(
        std::env::var_os("CORDIS_T056_DSH_ROOT")
            .expect("real T056 acceptance requires CORDIS_T056_DSH_ROOT"),
    );
    let packages = [
        ("web/web-fetch-http", "web-fetch-http"),
        ("../vendor/schemastery", "schemastery"),
        ("web/web", "web"),
        ("util/timeout", "timeout"),
        ("../vendor/cosmokit", "cosmokit"),
        ("typert/protocol", "typert-protocol"),
        ("llm/llm", "llm"),
        ("../vendor/cordis", "cordis"),
        ("util/values", "values"),
        ("util/crypto", "crypto"),
        ("util/brand", "brand"),
    ];
    let inputs = packages.map(|(relative, identity)| {
        PackageInput::new(
            root.join("packages").join(relative),
            ModuleSpecifier::parse(&format!("cordis-package://dsh-{identity}/")).unwrap(),
        )
    });
    PreparedPackageGraph::prepare(
        entry,
        inputs,
        [
            (
                "undici".to_owned(),
                cordis_js_exact_prototype::HostExternal::Source(
                    include_bytes!("../fixtures/t056/undici-host.mjs")
                        .as_slice()
                        .into(),
                ),
            ),
            (
                "node:module".to_owned(),
                cordis_js_exact_prototype::HostExternal::Module(
                    ModuleSpecifier::parse("node:module").unwrap(),
                ),
            ),
        ],
    )
    .unwrap()
}

#[test]
#[ignore = "dedicated verifier requires pinned DSH checkout"]
fn pinned_dsh_closure_prepares_all_eleven_real_packages() {
    let graph = real_dsh_graph("@deepseek-ai/dsh-web-fetch-http");
    assert_eq!(graph.package_names().count(), 11);
    assert_eq!(
        graph
            .entry_sha256("@deepseek-ai/dsh-web-fetch-http")
            .unwrap()
            .to_string(),
        "f37df40bae5b0b33d7ec7f4a80bc1a1bbb67d2f1a070e5703e91ba3ca6e72e9f"
    );
}

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("fixture/t056-package-graph").unwrap()
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/t056")
        .join(name)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_relative_bare_and_dynamic_graph_activates_as_a_real_fiber() {
    let graph = PreparedPackageGraph::prepare(
        "@fixture/app",
        [
            PackageInput::new(
                fixture("app"),
                ModuleSpecifier::parse("cordis-package://app/").unwrap(),
            ),
            PackageInput::new(
                fixture("dependency"),
                ModuleSpecifier::parse("cordis-package://dependency/").unwrap(),
            ),
        ],
        [],
    )
    .unwrap();
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain()).unwrap());
    let base = ForeignPlugin::new("fixture/t056-package-graph", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::from_prepared_graph(graph),
        ),
    )
    .unwrap();
    assert_eq!(
        definition.executor_definition().component_name(),
        Some("fixture-graph-component")
    );
    assert_eq!(
        definition.executor_definition().component_shape(),
        Some(V8ComponentShape::ObjectApply)
    );
    assert!(!definition.executor_definition().has_component_config());
    let plugin = base.with_inject(definition.executor_definition().inject());
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["moduleEvaluated"],
        true
    );
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_graph_registry_rejects_same_domain_url_mismatch_but_isolates_actors() {
    let graph_a = PreparedPackageGraph::prepare(
        "@fixture/app",
        [
            PackageInput::new(
                fixture("app"),
                ModuleSpecifier::parse("cordis-package://collision/").unwrap(),
            ),
            PackageInput::new(
                fixture("dependency"),
                ModuleSpecifier::parse("cordis-package://collision-dependency/").unwrap(),
            ),
        ],
        [],
    )
    .unwrap();
    let graph_b = PreparedPackageGraph::prepare(
        "@fixture/collision",
        [PackageInput::new(
            fixture("collision"),
            ModuleSpecifier::parse("cordis-package://collision/lib/").unwrap(),
        )],
        [],
    )
    .unwrap();
    let actor_a = Arc::new(V8ActorExecutor::start_compatibility_domain(domain()).unwrap());
    let base_a = ForeignPlugin::new("fixture/graph-a", Arc::clone(&actor_a));
    let definition_a = Plugin::prepare(
        &base_a,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::from_prepared_graph(graph_a.clone()),
        ),
    )
    .unwrap();
    let plugin_a = base_a.with_inject(definition_a.executor_definition().inject());
    let fiber_a = Context::new()
        .spawn(PreparedPlugin::from_input(plugin_a, definition_a))
        .await
        .unwrap();
    let base_a2 = ForeignPlugin::new("fixture/graph-a-second-owner", Arc::clone(&actor_a));
    let definition_a2 = Plugin::prepare(
        &base_a2,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::from_prepared_graph(graph_a),
        ),
    )
    .unwrap();
    let plugin_a2 = base_a2.with_inject(definition_a2.executor_definition().inject());
    let fiber_a2 = Context::new()
        .spawn(PreparedPlugin::from_input(plugin_a2, definition_a2))
        .await
        .unwrap();

    let other_domain = V8CompatibilityDomainId::new("fixture/t056-other-actor").unwrap();
    let actor_b =
        Arc::new(V8ActorExecutor::start_compatibility_domain(other_domain.clone()).unwrap());
    let base_b = ForeignPlugin::new("fixture/graph-b", Arc::clone(&actor_b));
    Plugin::prepare(
        &base_b,
        V8GuestConfig::package_module_plugin(
            other_domain,
            V8PackageModulePlugin::from_prepared_graph(graph_b.clone()),
        ),
    )
    .unwrap();

    let mismatch = Plugin::prepare(
        &ForeignPlugin::new("fixture/graph-a-mismatch", Arc::clone(&actor_a)),
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::from_prepared_graph(graph_b.clone()),
        ),
    )
    .err()
    .expect("same-domain URL mismatch must fail closed")
    .to_string();
    assert!(mismatch.contains("URL collision"), "{mismatch}");
    fiber_a.dispose().await.unwrap();
    let still_owned = Plugin::prepare(
        &ForeignPlugin::new("fixture/graph-a-still-owned", Arc::clone(&actor_a)),
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::from_prepared_graph(graph_b.clone()),
        ),
    )
    .err()
    .expect("second active Fiber must retain graph registration")
    .to_string();
    assert!(still_owned.contains("URL collision"), "{still_owned}");
    fiber_a2.dispose().await.unwrap();
    let reused = Plugin::prepare(
        &ForeignPlugin::new("fixture/graph-a-reuse", Arc::clone(&actor_a)),
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::from_prepared_graph(graph_b),
        ),
    )
    .unwrap();
    assert_eq!(
        reused.executor_definition().component_name(),
        Some("collision")
    );

    let equal_graph = PreparedPackageGraph::prepare(
        "@fixture/lease-counter",
        [PackageInput::new(
            fixture("lease-counter"),
            ModuleSpecifier::parse("cordis-package://lease-counter/").unwrap(),
        )],
        [],
    )
    .unwrap();
    let equal_base = ForeignPlugin::new("fixture/equal-live", Arc::clone(&actor_a));
    let equal_definition = Plugin::prepare(
        &equal_base,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::from_prepared_graph(equal_graph.clone()),
        ),
    )
    .unwrap();
    let equal_fiber = Context::new()
        .spawn(PreparedPlugin::from_input(equal_base, equal_definition))
        .await
        .unwrap();
    let failed_base = ForeignPlugin::new("fixture/equal-failed", Arc::clone(&actor_a));
    let failed_definition = Plugin::prepare(
        &failed_base,
        V8GuestConfig::package_module_plugin(
            domain(),
            V8PackageModulePlugin::from_prepared_graph(equal_graph.clone()),
        ),
    )
    .unwrap();
    let failed = Context::new()
        .spawn(PreparedPlugin::from_input(failed_base, failed_definition))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        failed.contains("second equal graph activation fails"),
        "{failed}"
    );
    assert_eq!(equal_fiber.state(), FiberState::Active);
    assert_eq!(
        Plugin::prepare(
            &ForeignPlugin::new("fixture/equal-still-loads", Arc::clone(&actor_a)),
            V8GuestConfig::package_module_plugin(
                domain(),
                V8PackageModulePlugin::from_prepared_graph(equal_graph),
            ),
        )
        .unwrap()
        .executor_definition()
        .component_name(),
        Some("lease-counter")
    );
    equal_fiber.dispose().await.unwrap();
    actor_a.release_owner_lease().await.unwrap();
    actor_b.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_t056_installs_standards_data_surface_and_host_fetch() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new("fixture/t056-web-profile", Arc::clone(&executor));
    let fixture = PackageFixture::new(
        br#"{"name":"profile","type":"module","exports":"./index.js"}"#,
        "index.js",
        "import 'cordis'; export const name='profile'; export const inject=[]; export async function apply() { const blob = new Blob([new Uint8Array([1,2]), 'x'], { type: 'TEXT/PLAIN' }); const form = new FormData(); form.append('x', 'a'); form.append('x', new File(['b'], 'b.txt')); globalThis.__cordisPackageServiceProbe = async () => ({ blobType: blob.type, blobBytes: [...new Uint8Array(await blob.arrayBuffer())], formValues: form.getAll('x').map(value => typeof value === 'string' ? value : value.name) }) }",
    );
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain(), fixture.plugin()),
    )
    .unwrap();
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    let snapshot = executor.snapshot();
    let capabilities = &snapshot.last_trace().unwrap()["capabilities"];
    assert_eq!(capabilities["streams"], true);
    assert_eq!(capabilities["blob"], true);
    assert_eq!(capabilities["fetchData"], true);
    assert_eq!(capabilities["fetch"], true);
    assert_eq!(snapshot.last_trace().unwrap()["blobType"], "text/plain");
    assert_eq!(
        snapshot.last_trace().unwrap()["blobBytes"],
        serde_json::json!([1, 2, 120])
    );
    assert_eq!(
        snapshot.last_trace().unwrap()["formValues"],
        serde_json::json!(["a", "b.txt"])
    );
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn minimal_rejects_the_t056_data_and_fetch_surface_during_activate() {
    for (label, profile) in [("minimal", V8EnvironmentProfile::Minimal)] {
        let domain = V8CompatibilityDomainId::new(format!("fixture/t056-missing-{label}")).unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain_with_environment(domain.clone(), profile)
                .unwrap(),
        );
        let base = ForeignPlugin::new(format!("fixture/{label}"), Arc::clone(&executor));
        let definition = Plugin::prepare(
            &base,
            V8GuestConfig::package_module_plugin(
                domain,
                V8PackageModulePlugin::new(
                    format!("file:///t056-missing-{label}/"),
                    br#"{"name":"missing","type":"module","exports":"./index.js"}"#,
                    "import 'cordis'; export const name='missing'; export const inject=[]; export function apply() { const names=['fetch','ReadableStream','Blob','FormData']; const present=names.filter(name => typeof globalThis[name] !== 'undefined'); if (present.length) throw new Error('unexpected T056 globals: ' + present.join(',')); throw new Error('T056 globals missing at activate: fetch,ReadableStream,Blob,FormData') }",
                ),
            ),
        )
        .unwrap();
        let error = Context::new()
            .spawn(PreparedPlugin::from_input(base, definition))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("activate"), "{error}");
        assert!(
            error.contains("T056 globals missing at activate: fetch,ReadableStream,Blob,FormData"),
            "{error}"
        );
        executor.release_owner_lease().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_request_construction_never_opens_fetch_accounting() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new("fixture/t056-invalid-request", Arc::clone(&executor));
    let fixture = PackageFixture::new(
        br#"{"name":"invalid-request","type":"module","exports":"./index.js"}"#,
        "index.js",
        "import 'cordis'; export const name='invalid-request'; export const inject=[]; export async function apply() { let rejected=false; try { await fetch('http://['); } catch (error) { rejected=error instanceof TypeError; } if (!rejected) throw new Error('invalid Request was accepted') }",
    );
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain(), fixture.plugin()),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    assert_eq!(fetch_activity(&executor).await, [0, 0, 0]);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undici_fetch_uses_host_network_and_standard_response_stream() {
    let server = AcceptanceServer::start();
    let carrier = carrier_package("carrier", &server.origin);
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new("fixture/t056-carrier", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain(), carrier.plugin()),
    )
    .unwrap();
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["carrierText"],
        "cordis carrier"
    );
    assert_eq!(executor.snapshot().last_trace().unwrap()["bodyUsed"], true);
    assert_eq!(executor.snapshot().last_trace().unwrap()["preAbort"], true);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["invalidRequest"],
        true
    );
    assert_eq!(executor.snapshot().last_trace().unwrap()["midAbort"], true);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["propagated"],
        true
    );
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["requestMethod"],
        "PATCH"
    );
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["requestHeader"],
        "arbitrary"
    );
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["requestBody"],
        "request-body"
    );
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["firstChunk"],
        "cordis "
    );
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["sameContract"],
        true
    );
    for key in [
        "textResult",
        "arrayBufferResult",
        "pipeResult",
        "iteratorResult",
        "valuesResult",
        "pipeThroughResult",
        "byobResult",
        "releaseResult",
        "lockedCancelResult",
        "lockedTextResult",
        "lockedDestinationResult",
    ] {
        assert_eq!(
            executor.snapshot().last_trace().unwrap()[key],
            "cordis carrier"
        );
    }
    for key in [
        "lockedCancelRejected",
        "lockedTextRejected",
        "preventPipeRejected",
        "iteratorThrowRejected",
        "failedPipe",
        "lockedDestinationRejected",
        "failedThroughRejected",
        "sourceErrorThroughRejected",
        "immutableHeaders",
        "convenienceErrorRejected",
    ] {
        assert_eq!(executor.snapshot().last_trace().unwrap()[key], true);
    }
    for key in [
        "preventPipeResult",
        "preventThroughResult",
        "iteratorThrowResult",
    ] {
        assert_eq!(executor.snapshot().last_trace().unwrap()[key], "carrier");
    }
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["cloneResults"],
        serde_json::json!(["cordis carrier", "cordis carrier"])
    );
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["teeResults"],
        serde_json::json!(["cordis carrier", "cordis carrier"])
    );
    assert_eq!(executor.snapshot().last_trace().unwrap()["hostEnv"], true);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["iteratorThrowShape"],
        "undefined"
    );
    let metadata = executor.snapshot().last_trace().unwrap()["metadata"].clone();
    assert_eq!(metadata["status"], 200);
    assert_eq!(metadata["statusText"], "OK");
    assert_eq!(metadata["redirected"], false);
    assert_eq!(metadata["type"], "basic");
    assert!(metadata["url"].as_str().unwrap().ends_with("/metadata"));
    assert_eq!(fetch_activity(&executor).await, [0, 0, 0]);
    fiber.restart().await.unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(executor.snapshot().live_domains(), 0);
}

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
        include_bytes!("../fixtures/t056/undici-host.mjs"),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_ledger_is_live_observable_and_generation_cleanup_is_exact() {
    let server = AcceptanceServer::start();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activation_failure_and_actor_shutdown_cancel_open_fetch_resources() {
    let server = AcceptanceServer::start();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_retires_the_fetch_owning_domain_with_zero_live_ledger() {
    let server = AcceptanceServer::start();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain(),
            V8EnvironmentProfile::WebT059,
        )
        .unwrap(),
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires pinned DSH checkout"]
async fn real_dsh_web_and_http_provider_activate_then_fetch_through_host_network() {
    let server = AcceptanceServer::start();
    let upstream = PathBuf::from(
        std::env::var_os("CORDIS_T056_DSH_ROOT")
            .expect("real T056 acceptance requires CORDIS_T056_DSH_ROOT"),
    );
    let package = |path: PathBuf| {
        let root = ModuleSpecifier::from_directory_path(path).unwrap();
        V8PackageModulePlugin::from_filesystem_package(root.to_string())
    };
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_host_modules(
            domain(),
            V8EnvironmentProfile::WebT059,
            std::collections::BTreeMap::from([(
                "@deepseek-ai/cordis".to_owned(),
                ModuleSpecifier::parse("cordis:host").unwrap(),
            )]),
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
        include_bytes!("../fixtures/t056/caller/package.json"),
        "index.js",
        include_bytes!("../fixtures/t056/caller/index.js"),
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

#[test]
fn evaluated_default_function_class_and_named_object_shapes_are_prepared() {
    const MANIFEST: &[u8] = br#"{"name":"shape","type":"module","exports":"./index.js"}"#;
    let executor = V8ActorExecutor::start_compatibility_domain(domain()).unwrap();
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
    let executor = V8ActorExecutor::start_compatibility_domain(domain()).unwrap();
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
    let executor = V8ActorExecutor::start_compatibility_domain(domain()).unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_config_failure_is_classified_at_lifecycle_activation() {
    const MANIFEST: &[u8] = br#"{"name":"config-failure","type":"module","exports":"./index.js"}"#;
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain()).unwrap());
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(domain()).unwrap());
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
