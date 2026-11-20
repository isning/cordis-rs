//! Rust-owned DSH Host with a build-selected JavaScript backend.

#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
#[path = "../../tests/dsh_static_client_t067.rs"]
mod acceptance;
#[path = "dsh_foreground/mod.rs"]
mod foreground;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--embedded-v8-version") {
        #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
        anyhow::bail!("the embedded V8 version requires a Deno/V8 Host build");
        #[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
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
        || std::env::args().nth(1).as_deref() == Some("--verify")
    {
        #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
        anyhow::bail!("the V8 acceptance runner requires a Deno/V8 Host build");
        #[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
        {
            acceptance::run_unchanged_web_profile().await;
            return Ok(());
        }
    }
    foreground::run().await
}
