use cordis_plugin_sdk::prelude::*;

#[cordis_plugin(name = "ok.plugin", bogus = "x")]
async fn bad_attr(_ctx: Context) -> PluginResult {
    Ok(())
}

fn main() {}
