//! Build script injecting the exact Rust target triple into `cordis-bundle`
//! and registering custom compile-time `cfg(verus)` check-cfg flag.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(verus)");
    let target = std::env::var("TARGET").unwrap_or_else(|_| {
        panic!("TARGET environment variable must be set by Cargo during build")
    });
    println!("cargo:rustc-env=CORDIS_HOST_TARGET_TRIPLE={target}");
    println!("cargo:rerun-if-env-changed=TARGET");
}
