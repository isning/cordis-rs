//! Link the optional Bun engine against its startup-loaded shared library.

use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rustc-check-cfg=cfg(cordis_bun_linked)");
    println!("cargo:rerun-if-env-changed=CORDIS_BUN_EMBED_LIB_DIR");
    if env::var_os("CARGO_FEATURE_EMBEDDED_BUN").is_none()
        || env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
    {
        return;
    }

    let Some(directory) = env::var_os("CORDIS_BUN_EMBED_LIB_DIR") else {
        return;
    };
    let directory = PathBuf::from(directory)
        .canonicalize()
        .expect("CORDIS_BUN_EMBED_LIB_DIR must be a valid library directory");
    let library = directory.join("libbun-cordis-wake.so");
    assert!(library.is_file(), "missing {}", library.display());
    println!("cargo:rerun-if-changed={}", library.display());
    println!("cargo:rustc-cfg=cordis_bun_linked");
    println!("cargo:rustc-link-search=native={}", directory.display());
    println!("cargo:rustc-link-lib=dylib=bun-cordis-wake");
}
