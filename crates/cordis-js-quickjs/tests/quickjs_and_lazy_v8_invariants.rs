//! Forward / invariant tests for Phase 3 S1:
//! - Tier 1: 280 concurrent QuickJS-tier plugin instances within < 20 MB RSS delta,
//!   with enforced `set_memory_limit` OOM trap and `set_interrupt_handler` infinite-loop trap.
//! - Tier 2: 0 V8 domains spawned by default; explicit Node/`WebT059`/V8-compat demand
//!   lazily mounts at most 1 shared `V8CompatibilityDomain` and reuses it across plugins.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cordis_core::Context;
use cordis_js_quickjs::{
    JsExecutionTier, LazyV8DomainManager, QuickJsDefinition, QuickJsError, QuickJsExecutor,
    QuickJsResourceLimits, detect_js_execution_tier,
};
use cordis_permissions::{
    PermissionChecker, PermissionGrant, PermissionPolicyConfig, PermissionPreset,
};
use cordis_plugin_abi::v1::PermissionEntitlements;
use cordis_plugin_sdk::permissions::ContainerDirs;

fn current_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb * 1024);
        }
    }
    None
}

#[test]
fn tier1_280_concurrent_quickjs_plugins_within_20mb_rss_with_oom_and_loop_traps() {
    let executor = QuickJsExecutor::with_default_limits(QuickJsResourceLimits {
        memory_limit_bytes: 256 * 1024, // 256 KiB per plugin
        max_execution_steps: 50_000,
        max_execution_time: Duration::from_millis(250),
    });

    let rss_before = current_rss_bytes();

    // 1. Spawn 280 concurrent isolated Tier 1 JS plugin instances.
    let mut runtimes = Vec::with_capacity(280);
    for i in 0..280usize {
        let rt = executor.spawn_runtime(format!("js.plugin.{i}"), None);
        let script = format!(
            r#"
            let counter = {i};
            let events = 0;
            function setup(ctx, cfg) {{
                ctx.provide("compute", (req) => {{
                    let total = counter;
                    for (let k = 0; k < 5; k++) {{
                        total += req.delta;
                    }}
                    return {{ id: {i}, total: total, label: cfg.tag }};
                }});
                ctx.on("ping", (ev) => {{
                    events += ev.n;
                }});
            }}
            function getEvents() {{ return events; }}
            "#
        );
        rt.load_and_setup(&script, serde_json::json!({ "tag": format!("p-{i}") }))
            .expect("setup JS plugin");
        runtimes.push(rt);
    }

    assert_eq!(executor.live_instance_count(), 280);

    // Measure RSS delta across all 280 live concurrent instances.
    if let (Some(before), Some(after)) = (rss_before, current_rss_bytes()) {
        let delta_bytes = after.saturating_sub(before);
        let max_budget_bytes = 20 * 1024 * 1024; // 20 MB RSS ceiling
        assert!(
            delta_bytes < max_budget_bytes,
            "280 concurrent QuickJS-tier instances exceeded 20 MB RSS delta: {} bytes",
            delta_bytes
        );
    }

    // Verify all 280 instances are genuinely live, isolated, and executable.
    for (i, rt) in runtimes.iter().enumerate() {
        let out = rt
            .invoke_service("compute", serde_json::json!({ "delta": 2 }))
            .expect("invoke service");
        assert_eq!(out["id"], serde_json::json!(i));
        assert_eq!(out["total"], serde_json::json!(i + 10));
        assert_eq!(out["label"], serde_json::json!(format!("p-{i}")));

        let fired = rt
            .dispatch_event("ping", serde_json::json!({ "n": 3 }))
            .expect("dispatch event");
        assert_eq!(fired, 1);
        let count = rt.call_function("getEvents", vec![]).expect("getEvents");
        assert_eq!(count.to_json(), serde_json::json!(3));
    }

    // 2. Enforced `set_memory_limit` OOM trap (both `Uint8Array` and string repeat).
    let oom_rt = executor.spawn_runtime("js.oom.probe", None);
    oom_rt.set_memory_limit(16 * 1024); // 16 KiB hard cap
    let err_buf = oom_rt
        .eval("let big = new Uint8Array(65536);")
        .expect_err("allocation above set_memory_limit must trap");
    assert!(
        matches!(err_buf, QuickJsError::MemoryLimitExceeded { limit_bytes: 16384, .. }),
        "expected MemoryLimitExceeded, got {err_buf:?}"
    );
    let err_str = oom_rt
        .eval(r#"let s = "abcdef01".repeat(8192);"#)
        .expect_err("string allocation above set_memory_limit must trap");
    assert!(
        matches!(err_str, QuickJsError::MemoryLimitExceeded { limit_bytes: 16384, .. }),
        "expected MemoryLimitExceeded, got {err_str:?}"
    );
    oom_rt.dispose().expect("dispose oom probe");

    // 3. Enforced `set_interrupt_handler` infinite-loop trap.
    let loop_rt = executor.spawn_runtime("js.loop.probe", None);
    let custom_handler_ticks = Arc::new(AtomicUsize::new(0));
    let ticks_clone = Arc::clone(&custom_handler_ticks);
    loop_rt.set_interrupt_handler(move |ctx| {
        ticks_clone.fetch_add(1, Ordering::Relaxed);
        ctx.steps >= 500
    });
    let err_loop = loop_rt
        .eval("while (true) {}")
        .expect_err("infinite while loop must be trapped by interrupt handler");
    assert!(
        matches!(err_loop, QuickJsError::Interrupted { steps, .. } if steps >= 500),
        "expected Interrupted, got {err_loop:?}"
    );
    assert!(custom_handler_ticks.load(Ordering::Relaxed) >= 500);

    // Also verify default step watchdog traps `for (;;)` without a custom handler.
    let for_loop_rt = executor.spawn_runtime(
        "js.forloop.probe",
        Some(QuickJsResourceLimits {
            memory_limit_bytes: 64 * 1024,
            max_execution_steps: 1_000,
            max_execution_time: Duration::from_secs(1),
        }),
    );
    let err_for = for_loop_rt
        .eval("let x = 0; for (;;) { x++; }")
        .expect_err("infinite for loop must be trapped by step watchdog");
    assert!(
        matches!(err_for, QuickJsError::Interrupted { .. }),
        "expected Interrupted, got {err_for:?}"
    );
    for_loop_rt.dispose().expect("dispose forloop probe");
    loop_rt.dispose().expect("dispose loop probe");

    // 4. Clean disposal releases all 280 instances.
    for rt in runtimes {
        rt.dispose().expect("dispose plugin");
    }
    assert_eq!(executor.live_instance_count(), 0);
}

#[test]
fn tier2_default_spawns_zero_v8_domains_and_explicit_demand_mounts_singleton() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let plain_js = dir.path().join("plain.mjs");
    std::fs::write(&plain_js, "export function setup(ctx) { ctx.provide('ok', () => 1); }\n")
        .expect("write plain.mjs");

    let node_js = dir.path().join("node_compat.mjs");
    std::fs::write(
        &node_js,
        "// @cordis-runtime node\nexport function setup(ctx) {}\n",
    )
    .expect("write node_compat.mjs");

    let web_t059_pkg = dir.path().join("web_t059_pkg");
    std::fs::create_dir_all(&web_t059_pkg).expect("mkdir pkg");
    std::fs::write(
        web_t059_pkg.join("package.json"),
        r#"{ "name": "web-t059-demo", "main": "index.mjs", "cordis": { "webT059": true } }"#,
    )
    .expect("write package.json");
    std::fs::write(web_t059_pkg.join("index.mjs"), "export function setup() {}\n")
        .expect("write index.mjs");

    // Tier classification invariants
    assert_eq!(
        detect_js_execution_tier(&plain_js, &serde_json::Value::Null, None),
        JsExecutionTier::QuickJsDefault
    );
    assert_eq!(
        detect_js_execution_tier(&node_js, &serde_json::Value::Null, None),
        JsExecutionTier::V8Compatibility
    );
    assert_eq!(
        detect_js_execution_tier(&web_t059_pkg, &serde_json::Value::Null, None),
        JsExecutionTier::V8Compatibility
    );
    assert_eq!(
        detect_js_execution_tier(
            Path::new("virtual.js"),
            &serde_json::json!({ "js_tier": "v8-compatibility" }),
            None
        ),
        JsExecutionTier::V8Compatibility
    );

    // Lazy singleton V8CompatibilityDomain invariants
    let manager = LazyV8DomainManager::new();
    let init_hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_clone = Arc::clone(&init_hook_calls);
    manager.set_init_hook(move |_| {
        hook_clone.fetch_add(1, Ordering::AcqRel);
    });

    // Default profile: 0 V8 domains spawned.
    assert!(!manager.is_mounted());
    assert_eq!(manager.mount_count(), 0);
    assert!(manager.current_domain().is_none());

    // First explicit Node/V8-compat plugin lazily mounts exactly 1 shared domain.
    let d1 = manager.get_or_mount_domain("plugin.node.first");
    assert!(manager.is_mounted());
    assert_eq!(manager.mount_count(), 1);
    assert_eq!(init_hook_calls.load(Ordering::Acquire), 1);

    // Second and third V8-compat plugins reuse the exact same singleton domain.
    let d2 = manager.get_or_mount_domain("plugin.webt059.second");
    let d3 = manager.get_or_mount_domain("plugin.v8.third");
    assert!(Arc::ptr_eq(&d1, &d2));
    assert!(Arc::ptr_eq(&d1, &d3));
    assert_eq!(manager.mount_count(), 1);
    assert_eq!(init_hook_calls.load(Ordering::Acquire), 1);
    assert_eq!(d1.plugin_count(), 3);
    assert_eq!(
        d1.mounted_plugins(),
        vec![
            "plugin.node.first".to_owned(),
            "plugin.webt059.second".to_owned(),
            "plugin.v8.third".to_owned(),
        ]
    );
}

#[tokio::test]
async fn quickjs_executor_mounts_as_cordis_core_plugin_and_enforces_permissions() {
    let executor = QuickJsExecutor::new();
    let dir = tempfile::TempDir::new().expect("tempdir");
    let dirs = ContainerDirs {
        data_dir: dir.path().join("data"),
        cache_dir: dir.path().join("cache"),
        tmp_dir: dir.path().join("tmp"),
    };
    let policy = PermissionPolicyConfig {
        preset: PermissionPreset::Standard,
        ..Default::default()
    };
    let grant = PermissionGrant::compile(
        "js.perm.demo",
        &PermissionEntitlements::default(),
        None,
        &policy,
        dirs,
    )
    .expect("compile grant");
    let checker = Arc::new(PermissionChecker::new(grant));

    let def = QuickJsDefinition::from_source(
        "js.perm.demo",
        r#"
        let disposed = false;
        function setup(ctx, cfg) {
            ctx.checkPermission("service:call");
            ctx.provide("echo", (payload) => ({ ok: true, msg: payload.msg, tag: cfg.tag }));
            ctx.onDispose(() => { disposed = true; });
        }
        "#,
    )
    .with_config(serde_json::json!({ "tag": "live" }))
    .with_permission_checker(Arc::clone(&checker));

    let prepared = executor.prepare_plugin(def).expect("prepare QuickJS plugin");
    let root = Context::new();
    let scope = root.spawn(prepared).await.expect("spawn QuickJS plugin");
    assert_eq!(executor.live_instance_count(), 1);

    let rt = executor
        .get_mounted_runtime("js.perm.demo")
        .expect("mounted runtime");
    let resp = rt
        .invoke_service("echo", serde_json::json!({ "msg": "hello" }))
        .expect("invoke echo service");
    assert_eq!(
        resp,
        serde_json::json!({ "ok": true, "msg": "hello", "tag": "live" })
    );

    // Denied permission fails closed inside JS.
    let denied = rt
        .eval(r#"ctx.checkPermission("sys:exec");"#)
        .expect_err("ungranted permission must fail closed");
    assert!(matches!(denied, QuickJsError::PermissionDenied(_)));
    drop(rt);

    scope.dispose().await.expect("dispose scope");
    assert_eq!(executor.live_instance_count(), 0);
    assert!(executor.get_mounted_runtime("js.perm.demo").is_none());
}
