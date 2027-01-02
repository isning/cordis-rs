use cordis_plugin_sdk::cordis_service;

#[cordis_service(name = "bad")]
pub struct NotATrait;

fn main() {}
