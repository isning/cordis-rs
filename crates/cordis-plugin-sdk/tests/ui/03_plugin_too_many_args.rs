use cordis_plugin_sdk::prelude::*;

#[cordis_plugin(name = "ok.plugin")]
async fn bad_sig(_ctx: Context, _cfg: (), _extra: u32) -> PluginResult {
    Ok(())
}

fn main() {}
