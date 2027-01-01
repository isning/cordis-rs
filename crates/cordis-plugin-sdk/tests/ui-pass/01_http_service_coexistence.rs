use cordis_plugin_sdk::{PluginResult, cordis_service};

#[cordis_service(name = "http.upper")]
pub trait HTTP {
    async fn r#type(&self, input: String) -> PluginResult<String>;
}

#[cordis_service(name = "http.mixed")]
pub trait Http {
    async fn r#type(&self, input: String) -> PluginResult<String>;
}

fn main() {
    let _ = (<HTTPService as cordis_plugin_sdk::CordisService>::SERVICE_NAME,
             <HttpService as cordis_plugin_sdk::CordisService>::SERVICE_NAME);
}
