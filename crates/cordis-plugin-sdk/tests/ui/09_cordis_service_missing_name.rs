use cordis_plugin_sdk::cordis_service;

#[cordis_service]
pub trait MissingName {
    fn ping(&self) -> cordis_plugin_sdk::PluginResult<()>;
}

fn main() {}
