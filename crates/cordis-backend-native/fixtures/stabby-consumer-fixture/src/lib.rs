use cordis_plugin_sdk::prelude::*;
use stabby_interop_contract::{ConsumerCfg, run_consumer};

#[cordis_plugin(name = "interop.so.consumer", inject = ["sdk.interop.calc"], export)]
async fn interop_so_consumer(ctx: Context, cfg: ConsumerCfg) -> PluginResult {
    run_consumer(ctx, cfg).await
}
