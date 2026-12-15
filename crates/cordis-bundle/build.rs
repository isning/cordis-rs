//! Build script injecting the exact Rust target triple into `cordis-bundle`.

fn main() {
    let target = std::env::var("TARGET").unwrap_or_else(|_| {
        panic!("TARGET environment variable must be set by Cargo during build")
    });
    println!("cargo:rustc-env=CORDIS_HOST_TARGET_TRIPLE={target}");
    println!("cargo:rerun-if-env-changed=TARGET");
}
