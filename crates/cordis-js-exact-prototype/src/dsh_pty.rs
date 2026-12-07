//! Ownership contract for the Linux x86_64 prebuild in the pinned DSH profile.

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::path::Path;

const PACKAGE: &str = "node-pty@1.2.0-beta.15_patch_hash=9d30053266d0f39d3debe894c675867f6782da6bcadbc94a693b3cfb9eff8ed0";
const PREBUILD: &str = "prebuilds/linux-x64/pty.node";
const SHA256: &str = "123792d8f22f36d519b21dfb6f4b716f9b18b9e579085ea2840d0773d88d35fd";

pub(crate) struct DshPtyAddon(pub(crate) Option<String>);

pub(crate) fn resolve(root: &Path) -> Result<DshPtyAddon> {
    if !cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )) {
        return Ok(DshPtyAddon(None));
    }
    let dependency = root
        .join("packages/subprocess/subprocess-local/node_modules/node-pty")
        .canonicalize()
        .context("resolve the DSH subprocess-local node-pty dependency")?;
    let expected = root
        .canonicalize()?
        .join("node_modules/.pnpm")
        .join(PACKAGE)
        .join("node_modules/node-pty");
    ensure!(
        dependency == expected,
        "unexpected DSH node-pty package identity"
    );
    // The package loader tries local builds and paths relative to lib/ as well.
    for shadow in [
        "build/Release/pty.node",
        "lib/build/Release/pty.node",
        "build/Debug/pty.node",
        "lib/build/Debug/pty.node",
        "lib/prebuilds/linux-x64/pty.node",
    ] {
        ensure!(
            !dependency.join(shadow).try_exists()?,
            "an alternate node-pty build competes with the pinned DSH prebuild"
        );
    }
    let addon = dependency.join(PREBUILD);
    validate(&addon)?;
    Ok(DshPtyAddon(Some(
        addon
            .to_str()
            .context("DSH addon path must be UTF-8")?
            .to_owned(),
    )))
}

pub(crate) fn validate(path: &Path) -> Result<()> {
    ensure!(
        path.canonicalize()? == path,
        "unexpected DSH pty.node location"
    );
    ensure!(
        format!("{:x}", Sha256::digest(std::fs::read(path)?)) == SHA256,
        "unexpected DSH pty.node digest"
    );
    Ok(())
}
