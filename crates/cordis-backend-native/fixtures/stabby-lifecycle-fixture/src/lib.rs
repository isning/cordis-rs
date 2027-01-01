//! Minimal unmodified `#[cordis_plugin]` compiled as a native `cdylib`
//! for `StabbyExecutor` lifecycle and panic containment verification.

use std::fs::OpenOptions;
use std::io::Write;

use cordis_plugin_sdk::prelude::*;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct FixtureConfig {
    pub label: String,
    pub log_path: String,
    #[serde(default = "default_mode")]
    pub mode: String,
}

fn default_mode() -> String {
    "normal".to_owned()
}

impl PluginConfig for FixtureConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.label.trim().is_empty() {
            return Err(ConfigError::field("label", "must not be empty"));
        }
        Ok(())
    }
}

fn append_log(path: &str, line: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")
}

struct TaskDropLogger {
    path: String,
    label: String,
}

impl Drop for TaskDropLogger {
    fn drop(&mut self) {
        let _ = append_log(&self.path, &format!("task_drop:{}", self.label));
    }
}

#[cordis_plugin(name = "fixture.stabby.lifecycle", export)]
pub async fn lifecycle_fixture(ctx: Context, cfg: FixtureConfig) -> PluginResult {
    append_log(&cfg.log_path, &format!("apply:{}", cfg.label))
        .map_err(|e| PluginError::new(e.to_string()))?;

    if cfg.mode == "panic" {
        panic!("intentional cdylib panic for {}", cfg.label);
    }
    if cfg.mode == "error" {
        return Err(PluginError::with_code(
            "fixture/error",
            format!("intentional error for {}", cfg.label),
        ));
    }

    let effect_path = cfg.log_path.clone();
    let effect_label = cfg.label.clone();
    ctx.effect_sync(move || {
        append_log(&effect_path, &format!("effect:{}", effect_label))
            .expect("append effect log line");
    })?;

    let task_path = cfg.log_path.clone();
    let task_label = cfg.label.clone();
    let _handle = ctx.spawn_task(async move {
        let _ = append_log(&task_path, &format!("task_start:{}", task_label));
        let _guard = TaskDropLogger {
            path: task_path,
            label: task_label,
        };
        std::future::pending::<()>().await;
    });

    Ok(())
}
