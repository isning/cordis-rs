use cordis_plugin_sdk::prelude::*;
use stabby_interop_contract::{ProviderCfg, run_provider};

#[cordis_plugin(name = "interop.so.provider", export)]
async fn interop_so_provider(ctx: Context, cfg: ProviderCfg) -> PluginResult {
    run_provider(ctx, cfg).await
}
