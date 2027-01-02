//! Build script registering custom compile-time `cfg(verus)` check-cfg flag.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(verus)");
    println!("cargo::rerun-if-changed=build.rs");
}
