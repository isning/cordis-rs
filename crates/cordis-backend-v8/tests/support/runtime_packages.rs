//! Filesystem packages for probes that exercise the official Node resolver.

use cordis_backend_v8::V8PackageModulePlugin;
use deno_core::ModuleSpecifier;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Temporary package directory fixture.
pub struct PackageFixture {
    path: PathBuf,
}

impl PackageFixture {
    /// Creates a new temporary package fixture.
    pub fn new(manifest: &[u8], entry: &str, source: impl AsRef<[u8]>) -> Self {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        let parent =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/runtime-verifier-packages");
        fs::create_dir_all(&parent).unwrap();
        let path = parent
            .canonicalize()
            .unwrap()
            .join(format!("{:032x}", u128::from_le_bytes(nonce)));
        fs::create_dir(&path).unwrap();
        let fixture = Self { path };
        let entry = fixture.path.join(entry);
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(fixture.path.join("package.json"), manifest).unwrap();
        fs::write(entry, source).unwrap();
        fixture
    }

    #[cfg(feature = "node-compat")]
    /// Symlinks an external package dependency under `node_modules`.
    pub fn link_dependency(&self, name: &str, package: &Path) {
        let link = self.path.join("node_modules").join(name);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        let package = package.canonicalize().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(package, link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(package, link).unwrap();
    }

    #[cfg(feature = "node-compat")]
    /// Links another `PackageFixture` under `node_modules`.
    pub fn add_dependency(&self, name: &str, package: &Self) {
        let destination = self.path.join("node_modules").join(name);
        fs::create_dir_all(&destination).unwrap();
        for entry in fs::read_dir(&package.path).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), destination.join(entry.file_name())).unwrap();
        }
    }

    /// Returns the default marker path inside the package root.
    pub fn marker(&self) -> PathBuf {
        self.path.join("entered")
    }

    /// Builds a `V8PackageModulePlugin` pointing at this package root.
    pub fn plugin(&self) -> V8PackageModulePlugin {
        V8PackageModulePlugin::from_filesystem_package(
            ModuleSpecifier::from_directory_path(&self.path)
                .unwrap()
                .to_string(),
        )
    }
}

impl Drop for PackageFixture {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            if std::thread::panicking() {
                eprintln!("failed to clean up package fixture: {error}");
            } else {
                panic!("failed to clean up package fixture: {error}");
            }
        }
    }
}
#[cfg(feature = "node-compat")]
/// Polls until `marker` exists on disk.
pub async fn wait_for_marker(marker: &Path) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !marker.is_file() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("guest never reached the interrupt checkpoint");
}
