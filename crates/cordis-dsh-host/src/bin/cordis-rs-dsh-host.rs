//! Rust-owned DSH Host with a build-selected JavaScript backend.

#[cfg(test)]
#[path = "../../../../tests/support/harness.rs"]
mod raw_test_harness;

#[cfg(test)]
pub(crate) mod harness {
    use std::sync::OnceLock;

    pub use super::raw_test_harness::*;

    fn warm_runtime_globals_once() {
        static GLOBALS_WARMED: OnceLock<()> = OnceLock::new();
        GLOBALS_WARMED.get_or_init(|| {
            let rt = super::raw_test_harness::aux_current_thread_runtime!();
            rt.block_on(async {
                #[cfg(feature = "v8")]
                {
                    let exec =
                        cordis_backend_v8::V8ActorExecutor::start().expect("start warmup V8 actor");
                    exec.shutdown().await.expect("shutdown warmup V8 actor");
                }
            });
        });
    }

    pub fn with_serialized_fd_guard<F>(test_name: &'static str, warmup: impl FnOnce(), run: F)
    where
        F: FnOnce(),
    {
        super::raw_test_harness::with_serialized_fd_guard(
            test_name,
            || {
                warmup();
                warm_runtime_globals_once();
            },
            run,
        );
    }
}

#[cfg(all(unix, feature = "v8"))]
#[path = "../../tests/dsh_host_suite/dsh_static_client.rs"]
mod acceptance;
#[cfg(all(
    unix,
    any(feature = "v8", all(feature = "bun-catalog", target_os = "linux"))
))]
#[path = "dsh_foreground/mod.rs"]
mod foreground;

#[cfg(all(
    unix,
    any(feature = "v8", all(feature = "bun-catalog", target_os = "linux"))
))]
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let command = std::env::args_os().nth(1);
    if command.as_deref() == Some(std::ffi::OsStr::new("--embedded-v8-version")) {
        #[cfg(not(feature = "v8"))]
        anyhow::bail!("the embedded V8 version requires a Deno/V8 Host build");
        #[cfg(feature = "v8")]
        {
            println!("{}", deno_core::v8::V8::get_version());
            return Ok(());
        }
    }
    if [
        "CORDIS_T070_EVENT_RECONNECT",
        "CORDIS_T071_SETTINGS_READ",
        "CORDIS_T072_SETTINGS_MUTATE",
        "CORDIS_T073_RESTART_PHASE",
        "CORDIS_T074_SESSIONS",
        "CORDIS_T075_PROMPT_RECEIPT",
        "CORDIS_T076_STREAM_REPLY",
        "CORDIS_T077_WORKSPACE_FILES",
        "CORDIS_T078_FILE_TRANSFER",
        "CORDIS_T079_TERMINAL_SHELL",
        "CORDIS_T080_PLUGIN_LAZY",
        "CORDIS_T081_INTERACTION",
        "CORDIS_T082_STAGE",
        "CORDIS_T121_LOADER_ACTIVATION",
    ]
    .iter()
    .any(|flag| std::env::var_os(flag).is_some())
        || command.as_deref() == Some(std::ffi::OsStr::new("--verify"))
    {
        #[cfg(not(feature = "v8"))]
        anyhow::bail!("the V8 acceptance runner requires a Deno/V8 Host build");
        #[cfg(feature = "v8")]
        {
            acceptance::run_unchanged_web_profile().await;
            return Ok(());
        }
    }
    foreground::run().await
}

#[cfg(not(unix))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("the DSH foreground host requires Unix process signals")
}

#[cfg(all(
    unix,
    not(any(feature = "v8", all(feature = "bun-catalog", target_os = "linux")))
))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("enable dsh-host for Deno/V8 or bun-catalog for Bun")
}
