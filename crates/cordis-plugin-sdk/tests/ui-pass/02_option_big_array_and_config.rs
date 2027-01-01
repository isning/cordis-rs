use std::sync::Arc;

use cordis_plugin_sdk::{JsonSchemaType, PluginConfig, PortableArrayWire, cordis_data};
use serde::{Deserialize, Serialize};

#[cordis_data]
pub struct BigArrayPayload {
    pub raw_signature: Option<[u8; 64]>,
    pub digest: Option<PortableArrayWire<u8, 64>>,
    #[serde(skip)]
    pub local_note: String,
}

#[derive(PluginConfig, Serialize, Deserialize)]
pub struct InnerCfg {
    pub endpoint: String,
}

#[derive(PluginConfig, Serialize, Deserialize)]
pub struct ExtraCfg {
    pub timeout_ms: u64,
}

#[derive(PluginConfig, Serialize, Deserialize)]
pub struct OuterCfg<T: JsonSchemaType> {
    pub custom: T,
    #[serde(flatten)]
    pub optional_inner: Option<InnerCfg>,
    #[serde(flatten)]
    pub boxed_extra: Box<ExtraCfg>,
    #[serde(flatten)]
    pub shared_inner: Arc<InnerCfg>,
    #[plugin_config(skip)]
    #[serde(skip)]
    pub runtime_only: u32,
}

fn main() {
    let schema = OuterCfg::<String>::json_schema();
    assert_eq!(schema["type"], "object");
    let _ = BigArrayPayload {
        raw_signature: Some([0xAB; 64]),
        digest: Some(PortableArrayWire::new([0u8; 64])),
        local_note: String::new(),
    };
}
