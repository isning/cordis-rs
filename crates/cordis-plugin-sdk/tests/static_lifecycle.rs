//! Static lifecycle tests for `cordis-plugin-sdk` and `#[cordis_plugin]`.
#![cfg(feature = "host-static")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::{Context as CoreContext, FiberState, Plugin};
use cordis_plugin_sdk::prelude::*;
use parking_lot::Mutex;
use tokio::sync::Notify;

#[derive(Default)]
struct LifecycleProbe {
    events: Mutex<Vec<String>>,
    active_tasks: AtomicUsize,
    task_started: Notify,
}

impl LifecycleProbe {
    fn record(&self, event: impl Into<String>) {
        self.events.lock().push(event.into());
    }

    fn snapshot(&self) -> Vec<String> {
        self.events.lock().clone()
    }
}

#[derive(Clone)]
struct GreeterConfig {
    prefix: String,
    probe: Arc<LifecycleProbe>,
}

impl PluginConfig for GreeterConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.prefix.trim().is_empty() {
            return Err(ConfigError::field("prefix", "must not be empty"));
        }
        Ok(())
    }
}

struct TaskDropGuard {
    label: String,
    probe: Arc<LifecycleProbe>,
}

impl Drop for TaskDropGuard {
    fn drop(&mut self) {
        self.probe.active_tasks.fetch_sub(1, Ordering::SeqCst);
        self.probe.record(format!("task_drop:{}", self.label));
    }
}

/// Idiomatic greeter plugin authored with `#[cordis_plugin]`.
#[cordis_plugin(name = "sdk.test.greeter", export = false)]
async fn greeter(ctx: Context, cfg: GreeterConfig) -> PluginResult {
    cfg.probe.record(format!("apply:{}", cfg.prefix));

    let effect_label = cfg.prefix.clone();
    let effect_probe = Arc::clone(&cfg.probe);
    ctx.effect(move || async move {
        effect_probe.record(format!("effect:{}", effect_label));
    })?;

    let task_label = cfg.prefix.clone();
    let task_probe = Arc::clone(&cfg.probe);
    task_probe.active_tasks.fetch_add(1, Ordering::SeqCst);
    let _task = ctx.spawn_task(async move {
        let _guard = TaskDropGuard {
            label: task_label,
            probe: Arc::clone(&task_probe),
        };
        task_probe.task_started.notify_one();
        std::future::pending::<()>().await;
    });

    Ok(())
}

/// Zero-config plugin with declarative `inject`.
#[cordis_plugin(name = "sdk.test.zero_cfg", struct_name = ZeroCfgPlugin, inject = ["demo.dep"], export = false)]
async fn zero_cfg(ctx: Context) -> PluginResult {
    ctx.effect_sync(|| {})?;
    Ok(())
}

#[derive(Clone, PluginConfig)]
#[allow(dead_code)]
struct DerivedConfig {
    enabled: bool,
}

#[cordis_plugin(name = "sdk.test.derived", export = false)]
async fn derived_plugin(_ctx: Context, _cfg: DerivedConfig) -> PluginResult {
    Ok(())
}

#[tokio::test]
async fn invalid_config_is_rejected_in_prepare_before_lifecycle_admission() {
    let probe = Arc::new(LifecycleProbe::default());
    let bad_cfg = GreeterConfig {
        prefix: "   ".to_owned(),
        probe: Arc::clone(&probe),
    };

    let err = greeter
        .prepare_plugin(bad_cfg)
        .err()
        .expect("invalid config must fail");
    assert_eq!(
        err,
        ConfigError::Field {
            field: "prefix".to_owned(),
            message: "must not be empty".to_owned(),
        }
    );
    assert!(probe.snapshot().is_empty());
}

#[tokio::test]
async fn full_fiber_lifecycle_ready_update_restart_era_swap_dispose() {
    let root = CoreContext::new();
    let probe = Arc::new(LifecycleProbe::default());

    assert_eq!(greeter.name(), "sdk.test.greeter");

    // 1. Spawn & ready (v1)
    let v1 = GreeterConfig {
        prefix: "v1".to_owned(),
        probe: Arc::clone(&probe),
    };
    let handle = root
        .spawn(greeter.prepare_plugin(v1).unwrap())
        .await
        .unwrap();
    assert_eq!(handle.ready().await.unwrap(), FiberState::Active);
    probe.task_started.notified().await;
    assert_eq!(probe.active_tasks.load(Ordering::SeqCst), 1);

    // 2. Update in place (v1 -> v2) cleans up v1 effect & task before v2 applies
    let v2 = GreeterConfig {
        prefix: "v2".to_owned(),
        probe: Arc::clone(&probe),
    };
    handle
        .update(greeter.prepare_change(v2).unwrap())
        .await
        .unwrap();
    probe.task_started.notified().await;
    assert_eq!(probe.active_tasks.load(Ordering::SeqCst), 1);

    // 3. Restart (v2 -> v2 fresh generation)
    handle.restart().await.unwrap();
    probe.task_started.notified().await;
    assert_eq!(probe.active_tasks.load(Ordering::SeqCst), 1);

    // 4. Era swap (v2 -> v3 new FiberHandle)
    let v3 = GreeterConfig {
        prefix: "v3".to_owned(),
        probe: Arc::clone(&probe),
    };
    let v3_handle = handle
        .era_swap(greeter.prepare_change(v3).unwrap())
        .await
        .unwrap();
    assert_eq!(v3_handle.ready().await.unwrap(), FiberState::Active);
    probe.task_started.notified().await;
    assert_eq!(probe.active_tasks.load(Ordering::SeqCst), 1);

    // 5. Dispose (v3) drains all effects and tasks cleanly
    v3_handle.dispose().await.unwrap();
    assert_eq!(probe.active_tasks.load(Ordering::SeqCst), 0);

    let events = probe.snapshot();
    assert!(events.contains(&"apply:v1".to_owned()));
    assert!(events.contains(&"effect:v1".to_owned()));
    assert!(events.contains(&"task_drop:v1".to_owned()));
    assert!(events.contains(&"apply:v2".to_owned()));
    assert!(events.contains(&"effect:v2".to_owned()));
    assert!(events.contains(&"task_drop:v2".to_owned()));
    assert!(events.contains(&"apply:v3".to_owned()));
    assert!(events.contains(&"effect:v3".to_owned()));
    assert!(events.contains(&"task_drop:v3".to_owned()));
}

#[tokio::test]
async fn zero_config_inject_and_derived_config_work_cleanly() {
    let root = CoreContext::new();

    assert_eq!(ZeroCfgPlugin.name(), "sdk.test.zero_cfg");
    let pending_handle = root
        .spawn(ZeroCfgPlugin.prepare_plugin(()).unwrap())
        .await
        .unwrap();
    // Waiting on injected service `demo.dep` -> starts Pending.
    assert_eq!(pending_handle.state(), FiberState::Pending);
    pending_handle.dispose().await.unwrap();

    // Derived PluginConfig works out of the box.
    let derived_handle = root
        .spawn(
            derived_plugin
                .prepare_plugin(DerivedConfig { enabled: true })
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(derived_handle.ready().await.unwrap(), FiberState::Active);
    derived_handle.dispose().await.unwrap();
}
