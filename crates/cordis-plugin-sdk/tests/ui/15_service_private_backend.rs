use cordis_plugin_sdk::{PluginResult, cordis_service};

#[cordis_service(name = "demo.priv")]
pub trait DemoPriv {
    async fn ping(&self) -> PluginResult<()>;
}

fn touch(svc: &DemoPrivService) {
    let _ = &svc.backend;
}

fn main() {
    let _ = touch;
}
