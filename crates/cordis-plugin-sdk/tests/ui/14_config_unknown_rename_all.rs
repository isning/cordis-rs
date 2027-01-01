use cordis_plugin_sdk::PluginConfig;
use serde::{Deserialize, Serialize};

#[derive(PluginConfig, Serialize, Deserialize)]
#[serde(rename_all = "weird_case")]
pub struct BadCfg {
    pub my_field: String,
}

fn main() {}
