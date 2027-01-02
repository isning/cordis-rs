//! Build script configuring Node-API linker flags for `cordis-dsh-host`.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");

    #[cfg(feature = "v8")]
    deno_napi::print_linker_flags("cordis-rs-node-host");

    // Keep Node-API symbols local in the standalone Bun host so native addons
    // bind against Bun's exported symbols rather than colliding with host symbols.
    #[cfg(all(not(feature = "v8"), feature = "bun-catalog"))]
    {
        let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
        let version_script = out_dir.join("bun-host.map");
        std::fs::write(
            &version_script,
            "{\n  local:\n    napi_*;\n    node_api_*;\n};\n",
        )
        .expect("write bun-host.map");
        println!(
            "cargo::rustc-link-arg-bin=cordis-rs-dsh-host=-Wl,--version-script={}",
            version_script.display()
        );
    }

    #[cfg(feature = "v8")]
    deno_napi::print_linker_flags("cordis-rs-dsh-host");

    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
    {
        if let Ok(output) = std::process::Command::new("g++")
            .arg("-print-file-name=libstdc++.so.6")
            .output()
            && output.status.success()
        {
            let lib = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let path = std::path::Path::new(&lib);
            if path.is_absolute()
                && let Some(dir) = path.parent()
            {
                let dir = dir.display();
                println!("cargo::rustc-link-arg-bin=cordis-rs-dsh-host=-Wl,-rpath,{dir}");
                println!("cargo::rustc-link-arg-bin=cordis-rs-dsh-host=-Wl,-L{dir}");
                println!(
                    "cargo::rustc-link-arg-bin=cordis-rs-dsh-host=-Wl,--push-state,--no-as-needed,-l:libstdc++.so.6,--pop-state"
                );
            }
        }
    }
}
