use cordis_plugin_sdk::prelude::*;

#[cordis_require_permission("admin")]
fn missing_namespace() -> PluginResult {
    Ok(())
}

fn main() {}
