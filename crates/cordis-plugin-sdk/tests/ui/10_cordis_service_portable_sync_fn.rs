use cordis_plugin_sdk::prelude::*;

#[cordis_service(name = "sdk.test.bad_portable", portable)]
trait BadPortable {
    fn sync_not_allowed(&self) -> PluginResult<u32>;
}

fn main() {}
