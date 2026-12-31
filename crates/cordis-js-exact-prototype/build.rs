//! Applies Deno's generated platform linker contract to the real Node-API Host binary.

fn main() {
    #[cfg(feature = "v8")]
    if std::env::var_os("CARGO_CFG_UNIX").is_some() {
        deno_napi::print_linker_flags("cordis-rs-node-host");
    }
    // This binary's selected runtime owns the Node-API ABI. Exporting
    // Deno's symbols would preempt Bun's when a native addon is loaded.
    #[cfg(all(not(feature = "v8"), feature = "bun-catalog"))]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg-bin=cordis-rs-dsh-host=-Wl,-rpath,$ORIGIN/lib");
        let exports = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"))
            .join("bun-host.map");
        std::fs::write(&exports, "{ local: napi_*; node_api_*; };\n")
            .expect("write Bun Host symbol visibility");
        println!(
            "cargo:rustc-link-arg-bin=cordis-rs-dsh-host=-Wl,--version-script={}",
            exports.display()
        );
    }
    #[cfg(all(feature = "v8", feature = "foreground"))]
    if std::env::var_os("CARGO_CFG_UNIX").is_some() {
        deno_napi::print_linker_flags("cordis-rs-dsh-host");
    }

    #[cfg(feature = "foreground")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu")
    {
        // Make libstdc++ a direct dependency: executable RUNPATH does not
        // propagate to a dependency of a dlopened addon.
        let mut flags = String::from("-Wl,--push-state,--no-as-needed");
        println!("cargo:rerun-if-env-changed=CORDIS_DSH_CXX_RUNTIME_LIB");
        if let Ok(dir) = std::env::var("CORDIS_DSH_CXX_RUNTIME_LIB") {
            let dir = std::path::Path::new(&dir);
            let libstdcxx = dir.join("libstdc++.so.6");
            assert!(
                dir.is_absolute() && libstdcxx.is_file(),
                "CORDIS_DSH_CXX_RUNTIME_LIB must be an absolute directory containing libstdc++.so.6: {}",
                dir.display()
            );
            flags.push_str(&format!(",-rpath,{}", dir.display()));
            println!(
                "cargo:rustc-link-arg-bin=cordis-rs-dsh-host=-L{}",
                dir.display()
            );
        }
        println!(
            "cargo:rustc-link-arg-bin=cordis-rs-dsh-host={flags},-l:libstdc++.so.6,--pop-state"
        );
    }
}
