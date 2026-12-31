//! T057 standard Web Crypto surface in the compatibility isolate.

#[path = "support/runtime_packages.rs"]
mod runtime_packages;
use runtime_packages::{PackageFixture, wait_for_marker};

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    PackageInput, PreparedPackageGraph, V8ActorExecutor, V8CompatibilityDomainId,
    V8EnvironmentProfile, V8GuestConfig,
};
use deno_core::ModuleSpecifier;
use std::{path::PathBuf, sync::Arc};

fn domain(label: &str) -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new(format!("fixture/t057-{label}")).unwrap()
}

async fn activate(
    label: &str,
    source: &str,
) -> (
    Arc<V8ActorExecutor>,
    cordis_core::FiberHandle,
    PackageFixture,
) {
    let domain = domain(label);
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new(format!("fixture/t057-{label}"), Arc::clone(&executor));
    let fixture = PackageFixture::new(
        br#"{"name":"t057","type":"module","exports":"./index.js"}"#,
        "index.js",
        source,
    );
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain, fixture.plugin()),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    (executor, fiber, fixture)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standard_crypto_surface_and_integer_array_semantics() {
    let source = "import 'cordis'; export const name='crypto'; export const inject=[]; export function apply() { const types=[Int8Array,Uint8Array,Uint8ClampedArray,Int16Array,Uint16Array,Int32Array,Uint32Array,BigInt64Array,BigUint64Array]; const same=types.every(T=>{const v=new T(1);return crypto.getRandomValues(v)===v}); const zero=new Uint8Array(0); const max=new Uint8Array(65536); let quota;try{crypto.getRandomValues(new Uint8Array(65537))}catch(e){quota=e?.name ?? String(e)} const invalid=[new Float32Array(1),new Float64Array(1),new DataView(new ArrayBuffer(1))].map(v=>{try{crypto.getRandomValues(v);return 'accepted'}catch(e){return e?.name ?? String(e)}}); const uuid=crypto.randomUUID(); globalThis.__cordisPackageServiceProbe=()=>({same,zero:crypto.getRandomValues(zero)===zero,max:crypto.getRandomValues(max)===max,quota,invalid,uuid,subtle:typeof crypto.subtle.digest,brand:crypto instanceof Crypto}) }";
    let (executor, fiber, _fixture) = activate("surface", source).await;
    assert_eq!(fiber.state(), FiberState::Active);
    let trace = executor.snapshot().last_trace().unwrap().clone();
    assert_eq!(trace["same"], true);
    assert_eq!(trace["zero"], true);
    assert_eq!(trace["max"], true);
    assert_eq!(trace["quota"], "QuotaExceededError");
    assert_eq!(
        trace["invalid"],
        serde_json::json!([
            "TypeMismatchError",
            "TypeMismatchError",
            "TypeMismatchError"
        ])
    );
    assert_eq!(trace["brand"], true);
    assert_eq!(trace["subtle"], "function");
    assert_eq!(trace["uuid"].as_str().unwrap().len(), 36);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crypto_is_available_outside_activation_and_survives_restart() {
    let source = "import 'cordis'; export const name='crypto'; export const inject=[]; const moduleUuid=crypto.randomUUID(); export function apply(){const x=crypto.getRandomValues(new Uint8Array(4));globalThis.__cordisPackageServiceProbe=()=>({moduleUuid,bytes:x.length,uuid:crypto.randomUUID()})}";
    let (executor, fiber, _fixture) = activate("lifecycle", source).await;
    let first = executor.snapshot();
    let trace = first.last_trace().unwrap();
    assert_eq!(trace["bytes"], 4);
    assert_eq!(trace["moduleUuid"].as_str().unwrap().len(), 36);
    fiber.restart().await.unwrap();
    let restarted = executor.snapshot();
    let new_traces = &restarted.completed_traces()[first.completed_traces().len()..];
    let trace = new_traces
        .last()
        .expect("restart must publish a fresh trace");
    assert_eq!(trace["bytes"], 4);
    assert_eq!(trace["uuid"].as_str().unwrap().len(), 36);
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subtle_digest_uses_native_extension() {
    let source = "import 'cordis'; export const name='crypto'; export const inject=[]; export async function apply(){const bytes=await crypto.subtle.digest('SHA-256',new Uint8Array([97,98,99]));globalThis.__cordisPackageServiceProbe=()=>({hex:Array.from(new Uint8Array(bytes)).map(x=>x.toString(16).padStart(2,'0')).join('')})}";
    let (executor, fiber, _fixture) = activate("digest", source).await;
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["hex"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_after_crypto_use_is_clean() {
    let (executor, _fiber, _fixture) = activate("shutdown", "import 'cordis'; export const name='crypto'; export const inject=[]; export function apply(){crypto.getRandomValues(new Uint8Array(16))}").await;
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_domains(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_after_crypto_use_shuts_down_cleanly() {
    let domain = domain("interrupt");
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new("fixture/t057-interrupt", Arc::clone(&executor));
    let source = "import 'cordis'; import {writeFileSync} from 'node:fs'; export const name='crypto'; export const inject=[]; export function apply(){crypto.getRandomValues(new Uint8Array(16));writeFileSync(new URL('./entered', import.meta.url), '');while(true){}}";
    let fixture = PackageFixture::new(
        br#"{"name":"t057","type":"module","exports":"./index.js"}"#,
        "index.js",
        source,
    );
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain, fixture.plugin()),
    )
    .unwrap();
    let marker = fixture.marker();
    let spawning = tokio::spawn(async move {
        Context::new()
            .spawn(PreparedPlugin::from_input(base, definition))
            .await
    });
    wait_for_marker(&marker).await;
    executor.interrupt().await.unwrap();
    assert!(
        spawning
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("interrupted")
    );
    executor.shutdown().await.unwrap();
    assert_eq!(executor.snapshot().live_domains(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires pinned DSH checkout"]
async fn unchanged_dsh_crypto_package_executes_through_prepared_caller() {
    let root = PathBuf::from(std::env::var_os("CORDIS_T057_DSH_ROOT").expect("pinned DSH root"));
    let graph = PreparedPackageGraph::prepare(
        "@fixture/t057-crypto-caller",
        [
            PackageInput::new(
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/t057/caller"),
                ModuleSpecifier::parse("cordis-package://t057-caller/").unwrap(),
            ),
            PackageInput::new(
                root.join("packages/util/crypto"),
                ModuleSpecifier::parse("cordis-package://t057-dsh-crypto/").unwrap(),
            ),
        ],
        [],
    )
    .unwrap();
    assert_eq!(graph.package_names().count(), 2);
    let fixture = PackageFixture::new(
        include_bytes!("../fixtures/t057/caller/package.json"),
        "lib/index.js",
        include_bytes!("../fixtures/t057/caller/lib/index.js"),
    );
    fixture.link_dependency(
        "@deepseek-ai/dsh-util-crypto",
        &root.join("packages/util/crypto"),
    );
    let domain = domain("real-util-crypto");
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new("fixture/t057-real-util-crypto", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain, fixture.plugin()),
    )
    .unwrap();
    let plugin = base.with_inject(definition.executor_definition().inject());
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let uuid = executor.snapshot().last_trace().unwrap()["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let bytes = uuid.as_bytes();
    assert_eq!(bytes.len(), 36);
    for index in [8, 13, 18, 23] {
        assert_eq!(bytes[index], b'-');
    }
    assert_eq!(bytes[14], b'4');
    assert!(matches!(bytes[19], b'8' | b'9' | b'a' | b'b'));
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| [8, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
    );
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().live_domains(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_js_crypto_function_remains_callable_after_origin_disposal() {
    let domain = domain("shared-domain");
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let prepare = |label: &str, source: &str| {
        let base = ForeignPlugin::new(format!("fixture/t057-{label}"), Arc::clone(&executor));
        let fixture = PackageFixture::new(
            br#"{"name":"t057","type":"module","exports":"./index.js"}"#,
            "index.js",
            source,
        );
        let definition = Plugin::prepare(
            &base,
            V8GuestConfig::package_module_plugin(domain.clone(), fixture.plugin()),
        )
        .unwrap();
        (PreparedPlugin::from_input(base, definition), fixture)
    };
    let (first, _first_fixture) = prepare(
        "origin",
        "import 'cordis'; export const name='origin'; export const inject=[]; export function apply(){globalThis.__t057PlainRandom=()=>crypto.getRandomValues(new Uint8Array(8));globalThis.__cordisPackageServiceProbe=()=>({ready:true})}",
    );
    let first = Context::new().spawn(first).await.unwrap();
    first.dispose().await.unwrap();
    let (second, _second_fixture) = prepare(
        "later",
        "import 'cordis'; export const name='later'; export const inject=[]; export function apply(){const bytes=globalThis.__t057PlainRandom();globalThis.__cordisPackageServiceProbe=()=>({length:bytes.length,uuid:crypto.randomUUID()})}",
    );
    let second = Context::new().spawn(second).await.unwrap();
    assert_eq!(second.state(), FiberState::Active);
    assert_eq!(executor.snapshot().last_trace().unwrap()["length"], 8);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["uuid"]
            .as_str()
            .unwrap()
            .len(),
        36
    );
    second.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
