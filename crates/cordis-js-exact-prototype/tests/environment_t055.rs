//! T055 explicit Web environment profile acceptance.

#[path = "support/runtime_packages.rs"]
mod runtime_packages;
use runtime_packages::PackageFixture;

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8EnvironmentProfile, V8GuestConfig,
    V8PackageModulePlugin,
};
use serde_json::json;
use std::sync::Arc;

fn domain() -> V8CompatibilityDomainId {
    V8CompatibilityDomainId::new("dsh/environment-t055").unwrap()
}

const MANIFEST: &[u8] = br#"{"name":"t055","type":"module","exports":"./index.js"}"#;
const ENVIRONMENT: &str = include_str!("../fixtures/scenarios/environment-t055.mjs");

fn workload(source: &str) -> PackageFixture {
    PackageFixture::new(MANIFEST, "index.js", source)
}

fn guest(fixture: &PackageFixture) -> V8GuestConfig {
    V8GuestConfig::package_module_plugin(domain(), fixture.plugin())
}

fn ordering_fixture() -> PackageFixture {
    workload(&format!(
        "{ENVIRONMENT}
export async function apply() {{
        const trace = await run();
        globalThis.__cordisPackageServiceProbe = () => ({{ trace }});
    }}"
    ))
}

fn pending_fixture(fail: bool, host: bool) -> PackageFixture {
    let host_timer = if host {
        "setTimeout(() => {}, 2147483647).unref(); queueMicrotask(() => setTimeout(() => {}, 2147483647).unref());"
    } else {
        ""
    };
    let failure = if fail {
        "throw new Error('t055 failure after timer admission');"
    } else {
        ""
    };
    workload(&format!(
        "{host_timer}
export function apply() {{
        setTimeout(() => {{ throw new Error('retired timer fired'); }}, 2147483647).unref();
        {failure}
    }}"
    ))
}

fn prepared_config(executor: &Arc<V8ActorExecutor>, config: V8GuestConfig) -> PreparedPlugin {
    let base = ForeignPlugin::new("dsh-environment-t055", Arc::clone(executor));
    let definition = Plugin::prepare(&base, config.clone()).unwrap();
    let plugin = base.with_inject(definition.executor_definition().inject());
    PreparedPlugin::from_input(plugin, definition)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_environment_preserves_order_url_and_abort_semantics_in_a_real_fiber() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fixture = ordering_fixture();
    let fiber = root
        .spawn(prepared_config(&executor, guest(&fixture)))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let expected = json!([
        [
            "url",
            "https://example.test/next?x=1&x=2",
            ["1", "2"],
            "x y"
        ],
        ["abort", true, true, true, 1],
        ["microtask"],
        ["promise"],
        ["timer"],
        ["timer-microtask"]
    ]);
    assert_eq!(
        executor
            .snapshot()
            .last_trace()
            .map(|trace| &trace["trace"]),
        Some(&expected)
    );

    fiber.restart().await.unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(
        executor
            .snapshot()
            .completed_traces()
            .iter()
            .filter_map(|entry| entry.get("trace").filter(|trace| trace.is_array()))
            .collect::<Vec<_>>(),
        [&expected, &expected],
    );
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn throwing_microtask_uses_the_uncaught_guest_error_channel_not_promise_rejection() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fixture = workload(&format!(
        "{ENVIRONMENT}
export const apply = runMicrotaskFailure;"
    ));
    let error = root
        .spawn(prepared_config(&executor, guest(&fixture)))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("activate"), "{error}");
    assert!(
        error.contains("TypeError: t055 uncaught microtask"),
        "{error}"
    );
    assert!(!error.contains("Promise rejection"), "{error}");
    assert_eq!(executor.snapshot().live_instances(), 0);

    let peer_fixture = ordering_fixture();
    let peer = root
        .spawn(prepared_config(&executor, guest(&peer_fixture)))
        .await
        .unwrap();
    assert_eq!(peer.state(), FiberState::Active);
    peer.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn minimal_profile_fails_at_the_explicit_environment_boundary() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
        )
        .unwrap(),
    );
    let root = Context::new();
    let config = V8GuestConfig::package_module_plugin(
        domain(),
        V8PackageModulePlugin::new(
            "file:///t055-minimal/",
            MANIFEST,
            format!(
                "{ENVIRONMENT}
export async function apply() {{ await run(); }}"
            ),
        ),
    );
    let error = root
        .spawn(prepared_config(&executor, config))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("activate"), "{error}");
    assert!(error.contains("URLSearchParams is not defined"), "{error}");
    assert_eq!(executor.snapshot().live_instances(), 0);
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn literal_inject_package_adapter_awaits_async_disposer_and_reports_rejection() {
    const MANIFEST: &[u8] = br#"{
      "name":"fixture-async-disposer","version":"1.0.0","type":"module",
      "main":"lib/legacy-main.js",
      "exports":{".":{"browser":"./lib/browser.js","import":"./lib/index.js","default":"./lib/default.js"}}
    }"#;
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let root = Context::new();
    let provider_fixture = workload("export function apply(ctx) { ctx.provide('skills', {}); }");
    let provider = root
        .spawn(prepared_config(&executor, guest(&provider_fixture)))
        .await
        .unwrap();
    let success_fixture = PackageFixture::new(
        MANIFEST,
        "lib/index.js",
        r#"const name = "async-success";
const inject = ["skills"];
queueMicrotask(() => { globalThis.__moduleMicrotaskRan = true; });
if ('__cordisEnvironmentController' in globalThis) throw new Error("environment lifecycle controller leaked");
let invalidTimerCallbackRejected = false;
try { setTimeout(123, 2147483647); } catch (error) { invalidTimerCallbackRejected = error instanceof TypeError; }
if (!invalidTimerCallbackRejected) throw new Error("setTimeout accepted a non-callable callback");
const opaqueTimer = setTimeout(() => { globalThis.__opaqueTimerFired = true; }, 2147483647);
opaqueTimer.owner = 123;
opaqueTimer.id = -1;
opaqueTimer.repeat = true;
clearTimeout(opaqueTimer);
const refTimer = setTimeout(() => { globalThis.__refTimerFired = true; }, 2147483647);
if (!refTimer.hasRef()) throw new Error("new timer is not referenced");
refTimer.unref();
if (refTimer.hasRef()) throw new Error("unref timer remained referenced");
refTimer.ref();
if (!refTimer.hasRef()) throw new Error("ref timer remained unreferenced");
clearTimeout(refTimer);
const moduleTimer = setTimeout(() => { globalThis.__moduleTimerFired = true; }, 2147483647);
clearTimeout(moduleTimer);
function apply() { return async () => {
  const disposerTimer = setTimeout(() => { globalThis.__disposerTimerFired = true; }, 2147483647);
  disposerTimer.unref();
  queueMicrotask(() => {
    const nestedTimer = setTimeout(() => { globalThis.__nestedDisposerTimerFired = true; }, 2147483647);
    nestedTimer.unref();
  });
  await Promise.resolve();
  globalThis.__asyncDisposed = true;
}; }
export { apply, inject, name };"#,
    );
    let success = root
        .spawn(prepared_config(&executor, guest(&success_fixture)))
        .await
        .unwrap();
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["packageEntry"],
        "./lib/index.js"
    );
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"].as_u64(),
        Some(0)
    );
    success.dispose().await.unwrap();
    let trace = executor.snapshot().last_trace().unwrap().clone();
    assert_eq!(trace["packageModuleClosed"], true);
    assert_eq!(trace["asyncDisposerAwaited"], true);
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"].as_u64(),
        Some(0)
    );

    let rejected_fixture = PackageFixture::new(
        MANIFEST,
        "lib/index.js",
        r#"const name = "async-rejected";
const inject = ["skills"];
function apply() { return async () => { await Promise.resolve(); throw new Error("async disposer rejected"); }; }
export { apply, inject, name };"#,
    );
    let rejected = root
        .spawn(prepared_config(&executor, guest(&rejected_fixture)))
        .await
        .unwrap();
    rejected.dispose().await.unwrap();
    let close = executor.snapshot().events().last().unwrap().clone();
    let diagnostic = close.diagnostic().unwrap();
    assert!(diagnostic.contains("close"), "{diagnostic}");
    assert!(
        diagnostic.contains("async disposer rejected"),
        "{diagnostic}"
    );
    assert_eq!(executor.snapshot().live_instances(), 1);
    assert_eq!(executor.snapshot().live_foreign_contexts(), 1);
    provider.dispose().await.unwrap();
    assert_eq!(executor.snapshot().live_instances(), 0);
    assert_eq!(executor.snapshot().live_foreign_contexts(), 0);
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_timer_is_generation_owned_across_restart_failure_and_disposal() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fixture = pending_fixture(false, false);
    let fiber = root
        .spawn(prepared_config(&executor, guest(&fixture)))
        .await
        .unwrap();
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"].as_u64(),
        Some(1)
    );
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimerOwners"].as_u64(),
        Some(1)
    );
    fiber.restart().await.unwrap();
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"].as_u64(),
        Some(1)
    );
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimerOwners"].as_u64(),
        Some(1)
    );
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["cancelledEnvironmentTimers"].as_u64(),
        Some(1)
    );
    fiber.dispose().await.unwrap();
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"].as_u64(),
        Some(0)
    );
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimerOwners"].as_u64(),
        Some(0)
    );
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["cancelledEnvironmentTimers"].as_u64(),
        Some(2)
    );

    let fixture = pending_fixture(true, false);
    let error = root
        .spawn(prepared_config(&executor, guest(&fixture)))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("t055 failure after timer admission"),
        "{error}"
    );
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"].as_u64(),
        Some(0)
    );
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimerOwners"].as_u64(),
        Some(0)
    );

    let peer_fixture = ordering_fixture();
    let peer = root
        .spawn(prepared_config(&executor, guest(&peer_fixture)))
        .await
        .unwrap();
    assert_eq!(peer.state(), FiberState::Active);
    peer.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
    assert_eq!(
        executor.snapshot().terminal_domain_ledger()["environmentTimers"].as_u64(),
        Some(0)
    );
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_global_timers_and_microtasks_close_at_terminal_shutdown() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fixture = pending_fixture(false, true);
    let fiber = root
        .spawn(prepared_config(&executor, guest(&fixture)))
        .await
        .unwrap();
    assert!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"]
            .as_u64()
            .is_some_and(|n| n >= 2)
    );
    fiber.dispose().await.unwrap();
    assert!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"]
            .as_u64()
            .is_some_and(|n| n >= 1)
    );
    executor.release_owner_lease().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(
        terminal.terminal_domain_ledger()["environmentTimers"].as_u64(),
        Some(0)
    );
    assert_eq!(
        terminal.terminal_domain_ledger()["environmentTimerOwners"].as_u64(),
        Some(0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_shutdown_cancels_live_generation_timers_without_polling_time() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let root = Context::new();
    let fixture = pending_fixture(false, false);
    let _fiber = root
        .spawn(prepared_config(&executor, guest(&fixture)))
        .await
        .unwrap();
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["environmentTimers"].as_u64(),
        Some(1)
    );
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(
        terminal.terminal_domain_ledger()["environmentTimers"].as_u64(),
        Some(0)
    );
    assert_eq!(
        terminal.terminal_domain_ledger()["environmentTimerOwners"].as_u64(),
        Some(0)
    );
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_interrupt_drops_the_timer_owning_environment_with_the_poisoned_domain() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let fixture = workload(
        "import { writeFileSync } from 'node:fs'; export function apply() {
        setTimeout(() => {}, 2147483647).unref();
        writeFileSync(new URL('./entered', import.meta.url), '');
        while (true) {}
    }",
    );
    let marker = fixture.marker();
    let root = Context::new();
    let spawning = tokio::spawn({
        let root = root.clone();
        let executor = Arc::clone(&executor);
        async move {
            root.spawn(prepared_config(&executor, guest(&fixture)))
                .await
        }
    });
    runtime_packages::wait_for_marker(&marker).await;
    executor.interrupt().await.unwrap();
    let error = spawning.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("interrupted"), "{error}");
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Interrupted);
    assert!(terminal.terminal_domain_ledger()["environmentTimers"].is_null());
    assert!(terminal.terminal_domain_ledger()["environmentTimerOwners"].is_null());
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}

#[cfg(feature = "foreground")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_abort_retires_v8_during_an_idle_callback() {
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let fixture = workload(
        "import { existsSync, writeFileSync } from 'node:fs';
        export function apply() {
            const trigger = new URL('./trigger', import.meta.url);
            const timer = setInterval(() => {
                if (!existsSync(trigger)) return;
                clearInterval(timer);
                writeFileSync(new URL('./entered', import.meta.url), '');
                while (true) {}
            }, 5);
        }",
    );
    let marker = fixture.marker();
    let root = Context::new();
    root.spawn(prepared_config(&executor, guest(&fixture)))
        .await
        .unwrap();
    std::fs::write(marker.with_file_name("trigger"), []).unwrap();
    runtime_packages::wait_for_marker(&marker).await;
    assert!(matches!(
        executor.interrupt().await,
        Err(cordis_js_exact_prototype::V8ActorError::Unavailable)
    ));

    executor.abort_foreground_execution();
    tokio::time::timeout(std::time::Duration::from_secs(5), executor.shutdown())
        .await
        .unwrap()
        .unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
