//! Build script generating the canonical `cordis:plugin@0.4.0` WIT constant and macro.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(verus)");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=wit/cordis-plugin.wit");

    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let wit_path = manifest_dir.join("wit").join("cordis-plugin.wit");
    let wit_source = fs::read_to_string(&wit_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", wit_path.display()));
    let literal = format!("{wit_source:?}");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR must be set"));
    let dest = out_dir.join("cordis_plugin_wit.rs");
    let generated = format!(
        "/// Canonical `cordis:plugin@0.4.0` WIT world definition generated from\n\
         /// `crates/cordis-plugin-abi/wit/cordis-plugin.wit`.\n\
         pub const CORDIS_PLUGIN_WIT: &str = {literal};\n\n\
         /// Feeds the canonical `cordis:plugin@0.4.0` WIT string literal into\n\
         /// proc-macro binding generators (`wit_bindgen::generate!` and\n\
         /// `wasmtime::component::bindgen!`).\n\
         #[macro_export]\n\
         macro_rules! with_cordis_plugin_wit {{\n\
             ($macro_path:path, {{ $($rest:tt)* }}) => {{\n\
                 $macro_path!({{\n\
                     inline: {literal},\n\
                     $($rest)*\n\
                 }});\n\
             }};\n\
         }}\n"
    );
    fs::write(&dest, generated)
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", dest.display()));
}
