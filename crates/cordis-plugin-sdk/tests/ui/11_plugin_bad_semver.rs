use cordis_plugin_sdk::{Context, PluginResult, cordis_plugin};

#[cordis_plugin(name = "demo.badver", version = "not-a-semver")]
pub async fn bad_ver(_ctx: Context) -> PluginResult<()> {
    Ok(())
}

fn main() {}
