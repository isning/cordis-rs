use cordis_plugin_sdk::prelude::*;

#[cordis_require_permission("db.sqlite:*")]
fn bad_wildcard() -> PluginResult {
    Ok(())
}

fn main() {}
