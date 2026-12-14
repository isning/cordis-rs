use cordis_plugin_sdk::prelude::*;

#[cordis_plugin(name = "../evil")]
async fn bad_id(_ctx: Context) -> PluginResult {
    Ok(())
}

fn main() {}
