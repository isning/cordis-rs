//! Ownership contract for the Linux x86_64 prebuild in the pinned DSH profile.

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::path::Path;

const PACKAGE: &str = "node-pty@1.2.0-beta.15_patch_hash=9d30053266d0f39d3debe894c675867f6782da6bcadbc94a693b3cfb9eff8ed0";
const PREBUILD: &str = "prebuilds/linux-x64/pty.node";
const EXPECTED_SHA256: [u8; 32] = [
    0x12, 0x37, 0x92, 0xd8, 0xf2, 0x2f, 0x36, 0xd5, 0x19, 0xb2, 0x1d, 0xfb, 0x6f, 0x4b, 0x71, 0x6f,
    0x9b, 0x18, 0xb9, 0xe5, 0x79, 0x08, 0x5e, 0xa2, 0x84, 0x0d, 0x07, 0x73, 0xd8, 0x8d, 0x35, 0xfd,
];

pub(crate) struct DshPtyAddon(pub(crate) Option<String>);

pub(crate) fn resolve(root: &Path) -> Result<DshPtyAddon> {
    if !cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )) {
        return Ok(DshPtyAddon(None));
    }
    resolve_in_root(root)
}

fn resolve_in_root(root: &Path) -> Result<DshPtyAddon> {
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
    // Inspect via symlink_metadata so even a dangling symlink shadow is rejected.
    for shadow in [
        "build/Release/pty.node",
        "lib/build/Release/pty.node",
        "build/Debug/pty.node",
        "lib/build/Debug/pty.node",
        "lib/prebuilds/linux-x64/pty.node",
    ] {
        match std::fs::symlink_metadata(dependency.join(shadow)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(_) => {
                anyhow::bail!("an alternate node-pty build competes with the pinned DSH prebuild")
            }
            Err(error) => {
                return Err(error).context("inspect DSH node-pty shadow prebuild path");
            }
        }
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
    const MAX_DSH_PTY_ADDON_BYTES: u64 = 16 * 1024 * 1024;
    ensure!(
        path.canonicalize()? == path,
        "unexpected DSH pty.node location"
    );
    let mut file = cordis_bundle::safe_fs::open_regular_file(
        path,
        cordis_bundle::safe_fs::SymlinkPolicy::NoFollow,
    )?;
    let len = file.metadata()?.len();
    ensure!(
        len <= MAX_DSH_PTY_ADDON_BYTES,
        "DSH pty.node size {len} exceeds maximum {MAX_DSH_PTY_ADDON_BYTES} bytes"
    );
    let mut hasher = Sha256::new();
    let copied = std::io::copy(&mut file, &mut hasher)?;
    ensure!(
        copied <= MAX_DSH_PTY_ADDON_BYTES,
        "DSH pty.node grew past maximum {MAX_DSH_PTY_ADDON_BYTES} bytes while hashing"
    );
    let digest = hasher.finalize();
    ensure!(
        digest.as_slice() == EXPECTED_SHA256,
        "unexpected DSH pty.node digest"
    );
    Ok(())
}

/// Resolve and return an injectable [`cordis_backend_v8::DshPtyAddonSpec`].
pub fn resolve_spec(root: &Path) -> Result<cordis_backend_v8::DshPtyAddonSpec> {
    let addon = resolve(root)?;
    Ok(cordis_backend_v8::DshPtyAddonSpec::new(
        addon.0,
        Some(std::sync::Arc::new(validate)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsh_pty_validate_and_shadow_symlink_interception_table() {
        let dir = std::env::temp_dir().join(format!(
            "cordis-dsh-pty-test-{:016x}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let wrong_file = dir.join("pty.node");
        std::fs::write(&wrong_file, b"not-the-pinned-addon").unwrap();
        let err = validate(&wrong_file).expect_err("wrong digest must fail closed");
        assert!(err.to_string().contains("digest"), "{err:#}");

        #[cfg(unix)]
        {
            let link_file = dir.join("pty-link.node");
            std::os::unix::fs::symlink(&wrong_file, &link_file).unwrap();
            let err = validate(&link_file).expect_err("symlink location must fail closed");
            assert!(err.to_string().contains("location"), "{err:#}");

            // Build synthetic pnpm tree with a dangling symlink at a shadow path.
            let pnpm_pkg = dir
                .join("node_modules/.pnpm")
                .join(PACKAGE)
                .join("node_modules/node-pty");
            let sub_local = dir.join("packages/subprocess/subprocess-local/node_modules");
            std::fs::create_dir_all(pnpm_pkg.join("lib/build/Release")).unwrap();
            std::fs::create_dir_all(&sub_local).unwrap();
            std::os::unix::fs::symlink(&pnpm_pkg, sub_local.join("node-pty")).unwrap();
            std::os::unix::fs::symlink(
                dir.join("nonexistent-target.node"),
                pnpm_pkg.join("lib/build/Release/pty.node"),
            )
            .unwrap();
            let shadow_err = resolve_in_root(&dir)
                .err()
                .expect("dangling shadow symlink must fail closed");
            assert!(
                shadow_err.to_string().contains("competes with the pinned"),
                "{shadow_err:#}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
