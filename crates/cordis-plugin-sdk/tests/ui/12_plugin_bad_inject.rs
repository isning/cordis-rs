use cordis_plugin_sdk::{Context, PluginResult, cordis_plugin};

#[cordis_plugin(name = "demo.badinj", inject = [""])]
pub async fn bad_inject(_ctx: Context) -> PluginResult<()> {
    Ok(())
}

fn main() {}
