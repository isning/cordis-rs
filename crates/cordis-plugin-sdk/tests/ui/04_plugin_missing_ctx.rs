use cordis_plugin_sdk::prelude::*;

#[cordis_plugin(name = "ok.plugin")]
async fn no_args() -> PluginResult {
    Ok(())
}

fn main() {}
