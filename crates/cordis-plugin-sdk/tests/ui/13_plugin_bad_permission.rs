use cordis_plugin_sdk::{Context, PluginResult, cordis_plugin};

#[cordis_plugin(name = "demo.badperm", permissions = ["*"])]
pub async fn bad_perm(_ctx: Context) -> PluginResult<()> {
    Ok(())
}

fn main() {}
