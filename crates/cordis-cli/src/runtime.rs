//! Shared native runtime (`S2`) CLI support:
//! - Non-circular `abi_hash` + `bundle_sha256` + `(host_triple, target_triple)` `sdk-meta` manifest
//! - Graph-wide `RUSTC_WRAPPER` argument rewriting (`--extern` target & proc-macro + dual `-L dependency=`)
//! - `runtime_deps` schema, auto-fetch (`file://` / `http(s)://`), strict SHA-256 verification, and `cordis runtime gc`

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, DirBuilder};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Environment variable pointing to the serialized [`RustcWrapperConfig`] JSON file.
pub const ENV_RUSTC_WRAPPER_CONFIG: &str = "CORDIS_RUSTC_WRAPPER_CONFIG";
/// Environment variable set to `"1"` when Cargo invokes `cordis` as `RUSTC_WRAPPER`.
pub const ENV_RUSTC_WRAPPER_ACTIVE: &str = "CORDIS_RUSTC_WRAPPER_ACTIVE";

/// Magic header for deterministic Cordis native runtime archives.
pub const RUNTIME_ARCHIVE_MAGIC: &[u8; 8] = b"CORDISRT";
/// Current wire format version for runtime archives.
pub const RUNTIME_ARCHIVE_VERSION: u8 = 1;

static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// Shared native runtime linkage mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SharedRuntimeMode {
    /// Share both `libstd` and the `cordis-plugin-sdk` dylib across the entire Cargo graph.
    SharedRuntime,
    /// Share only `libstd` via `-C prefer-dynamic`.
    SharedStd,
}

/// Plugin-declared shared native runtime dependency metadata (`runtime_deps`)
/// emitted in `cordis.bundle.json` for `--shared-runtime` and `--shared-std` builds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDeps {
    pub abi_hash: String,
    pub bundle_sha256: String,
    pub soname: String,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_soname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl RuntimeDeps {
    pub fn validate(&self) -> Result<(), String> {
        validate_hex(&self.abi_hash, 16, "runtime_deps.abi_hash")?;
        validate_hex(&self.bundle_sha256, 64, "runtime_deps.bundle_sha256")?;
        validate_single_filename(&self.filename, "runtime_deps.filename")?;
        if self.soname.trim().is_empty() || self.soname.contains('\0') {
            return Err("runtime_deps.soname must be non-empty without NUL bytes".to_owned());
        }
        if let Some(ref sdk_file) = self.sdk_filename {
            validate_single_filename(sdk_file, "runtime_deps.sdk_filename")?;
        }
        if let Some(ref sdk_so) = self.sdk_soname
            && (sdk_so.trim().is_empty() || sdk_so.contains('\0'))
        {
            return Err("runtime_deps.sdk_soname must be non-empty without NUL bytes".to_owned());
        }
        Ok(())
    }
}

/// Non-circular build inputs for computing the 16-hex `abi_hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiHashInputs {
    pub rustc_version: String,
    pub std_svh: String,
    pub target_triple: String,
    pub panic_mode: String,
    pub sdk_lockfile_sha256: String,
}

impl AbiHashInputs {
    pub fn compute_abi_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"cordis-runtime-abi-v1\0");
        hasher.update(self.rustc_version.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.std_svh.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.target_triple.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.panic_mode.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.sdk_lockfile_sha256.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(16);
        for byte in &digest[..8] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }
}

/// Single pre-baked crate entry in `sdk-meta/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdkMetaCrateEntry {
    pub crate_name: String,
    /// `"rlib"`, `"dylib"`, or `"proc-macro"`.
    pub kind: String,
    pub version: String,
    #[serde(default)]
    pub features: Vec<String>,
    pub artifact_filename: String,
}

/// Build-time-only `(host_triple, target_triple)`-keyed dev archive manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdkMetaManifest {
    pub host_triple: String,
    pub target_triple: String,
    pub abi_hash: String,
    pub bundle_sha256: String,
    pub rustc_version: String,
    pub std_soname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_soname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_import_lib: Option<String>,
    #[serde(default)]
    pub crates: Vec<SdkMetaCrateEntry>,
}

/// Configuration passed via `CORDIS_RUSTC_WRAPPER_CONFIG` to `cordis` running as `RUSTC_WRAPPER`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RustcWrapperConfig {
    pub mode: SharedRuntimeMode,
    pub store_dir: PathBuf,
    pub sdk_meta_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<SdkMetaManifest>,
}

/// Validates that the developer's `host_triple` matches `sdk-meta/manifest.json`.
pub fn validate_sdk_meta_host(manifest: &SdkMetaManifest, current_host: &str) -> Result<(), String> {
    if manifest.host_triple != current_host {
        return Err(format!(
            "sdk-meta host_triple mismatch: manifest requires '{}', current host is '{}'. \
             Use `--shared-std` instead of `--shared-runtime` on mismatched hosts.",
            manifest.host_triple, current_host
        ));
    }
    Ok(())
}

/// Rewrites `rustc` CLI arguments across the entire Cargo build graph for
/// `--shared-runtime` / `--shared-std`.
///
/// Invariants:
/// 1. Skips probe calls (`-vV`, `--version`, `--print`), host `build.rs` scripts,
///    and host `proc-macro` crate *build* invocations untouched.
/// 2. For every non-manifest target crate (user crates, intermediate contract
///    crates, and transitive crates.io deps), rewrites matching target
///    (`rlib`/`dylib`) AND `proc-macro` `--extern` paths in-place to the
///    hash-addressed runtime store.
/// 3. Appends BOTH `-L dependency=<sdk_meta_dir>` AND `-L dependency=<store_dir>`
///    without duplicating existing `-L` or `-C prefer-dynamic` flags.
/// 4. On macOS target `cdylib`s, injects `-C link-arg=-Wl,-rpath,@loader_path`.
pub fn rewrite_rustc_args(args: &[String], config: &RustcWrapperConfig) -> Vec<String> {
    if should_skip_rustc_invocation(args) {
        return args.to_vec();
    }

    let mut extern_map: BTreeMap<String, PathBuf> = BTreeMap::new();
    if config.mode == SharedRuntimeMode::SharedRuntime
        && let Some(ref manifest) = config.manifest
    {
        for entry in &manifest.crates {
            let resolved = match entry.kind.as_str() {
                "dylib" => config.store_dir.join(&entry.artifact_filename),
                "rlib" | "proc-macro" => config.sdk_meta_dir.join(&entry.artifact_filename),
                _ => continue,
            };
            extern_map.insert(entry.crate_name.clone(), resolved);
        }
    }

    let mut out = Vec::with_capacity(args.len() + 8);
    let mut has_prefer_dynamic = false;
    let mut has_macos_loader_rpath = false;
    let mut is_cdylib = false;
    let mut target_triple: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];

        if arg == "--crate-type"
            && let Some(next) = args.get(i + 1)
        {
            if next == "cdylib" {
                is_cdylib = true;
            }
            out.push(arg.clone());
            out.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(ct) = arg.strip_prefix("--crate-type=") {
            if ct == "cdylib" {
                is_cdylib = true;
            }
            out.push(arg.clone());
            i += 1;
            continue;
        }

        if arg == "--target"
            && let Some(next) = args.get(i + 1)
        {
            target_triple = Some(next.clone());
            out.push(arg.clone());
            out.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(t) = arg.strip_prefix("--target=") {
            target_triple = Some(t.to_owned());
            out.push(arg.clone());
            i += 1;
            continue;
        }

        if arg == "-C"
            && let Some(next) = args.get(i + 1)
        {
            if next == "prefer-dynamic" || next == "prefer-dynamic=yes" {
                has_prefer_dynamic = true;
            }
            if next == "link-arg=-Wl,-rpath,@loader_path" {
                has_macos_loader_rpath = true;
            }
            out.push(arg.clone());
            out.push(next.clone());
            i += 2;
            continue;
        }
        if arg == "-Cprefer-dynamic" || arg == "-Cprefer-dynamic=yes" {
            has_prefer_dynamic = true;
            out.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "-Clink-arg=-Wl,-rpath,@loader_path" {
            has_macos_loader_rpath = true;
            out.push(arg.clone());
            i += 1;
            continue;
        }

        // Rewrite `--extern <spec>` or `--extern=<spec>` in place.
        if arg == "--extern"
            && let Some(spec) = args.get(i + 1)
        {
            out.push(arg.clone());
            out.push(rewrite_extern_spec(spec, &extern_map));
            i += 2;
            continue;
        }
        if let Some(spec) = arg.strip_prefix("--extern=") {
            out.push(format!("--extern={}", rewrite_extern_spec(spec, &extern_map)));
            i += 1;
            continue;
        }

        out.push(arg.clone());
        i += 1;
    }

    // Append `-L dependency=<sdk_meta_dir>` and `-L dependency=<store_dir>` (deduplicated).
    if config.mode == SharedRuntimeMode::SharedRuntime {
        let sdk_meta_arg = format!("dependency={}", config.sdk_meta_dir.display());
        if !has_lib_search_path(&out, &sdk_meta_arg) {
            out.push("-L".to_owned());
            out.push(sdk_meta_arg);
        }
    }
    if !config.store_dir.as_os_str().is_empty() {
        let store_arg = format!("dependency={}", config.store_dir.display());
        if !has_lib_search_path(&out, &store_arg) {
            out.push("-L".to_owned());
            out.push(store_arg);
        }
    }

    if !has_prefer_dynamic {
        out.push("-C".to_owned());
        out.push("prefer-dynamic".to_owned());
    }

    let is_macos_target = match target_triple.as_deref() {
        Some(t) => t.contains("apple-darwin"),
        None => cfg!(target_os = "macos"),
    };
    if is_cdylib && is_macos_target && !has_macos_loader_rpath {
        out.push("-C".to_owned());
        out.push("link-arg=-Wl,-rpath,@loader_path".to_owned());
    }

    out
}

fn should_skip_rustc_invocation(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-vV" | "-V" | "--version" | "--print") || arg.starts_with("--print=") {
            return true;
        }
        if arg == "--crate-name"
            && let Some(name) = args.get(i + 1)
        {
            if name == "build_script_build" || name.starts_with("build_script_") {
                return true;
            }
            i += 2;
            continue;
        }
        if let Some(name) = arg.strip_prefix("--crate-name=")
            && (name == "build_script_build" || name.starts_with("build_script_"))
        {
            return true;
        }
        if arg == "--crate-type"
            && let Some(ct) = args.get(i + 1)
        {
            if ct == "proc-macro" {
                return true;
            }
            i += 2;
            continue;
        }
        if arg == "--crate-type=proc-macro" {
            return true;
        }
        i += 1;
    }
    false
}

fn rewrite_extern_spec(spec: &str, extern_map: &BTreeMap<String, PathBuf>) -> String {
    let Some((lhs, _old_path)) = spec.split_once('=') else {
        return spec.to_owned();
    };
    // Handle optional modifiers like `noprelude:serde` or `force:cordis_plugin_macros`.
    let (prefix, crate_name) = match lhs.rsplit_once(':') {
        Some((mods, name)) => (Some(mods), name),
        None => (None, lhs),
    };
    let Some(replacement) = extern_map.get(crate_name) else {
        return spec.to_owned();
    };
    match prefix {
        Some(mods) => format!("{mods}:{crate_name}={}", replacement.display()),
        None => format!("{crate_name}={}", replacement.display()),
    }
}

fn has_lib_search_path(args: &[String], expected: &str) -> bool {
    let compact = format!("-L{expected}");
    let mut i = 0;
    while i < args.len() {
        if args[i] == compact {
            return true;
        }
        if args[i] == "-L"
            && let Some(next) = args.get(i + 1)
            && next == expected
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Executes `rustc` in `RUSTC_WRAPPER` mode using `CORDIS_RUSTC_WRAPPER_CONFIG`.
pub fn run_rustc_wrapper(rustc_and_args: &[String]) -> Result<ExitCode, String> {
    let (rustc, raw_args) = rustc_and_args
        .split_first()
        .ok_or_else(|| "rustc-wrapper requires <rustc> [args...]".to_owned())?;

    let final_args = if let Ok(cfg_path) = std::env::var(ENV_RUSTC_WRAPPER_CONFIG)
        && !cfg_path.is_empty()
    {
        let raw = fs::read_to_string(&cfg_path).map_err(|e| {
            format!("failed to read {ENV_RUSTC_WRAPPER_CONFIG} '{cfg_path}': {e}")
        })?;
        let config: RustcWrapperConfig = serde_json::from_str(&raw).map_err(|e| {
            format!("failed to parse {ENV_RUSTC_WRAPPER_CONFIG} '{cfg_path}': {e}")
        })?;
        rewrite_rustc_args(raw_args, &config)
    } else {
        raw_args.to_vec()
    };

    let status = Command::new(rustc)
        .args(&final_args)
        .status()
        .map_err(|e| format!("failed to execute wrapped rustc '{rustc}': {e}"))?;
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

/// Summary of `cordis runtime gc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeGcSummary {
    pub preserved: Vec<String>,
    pub removed: Vec<String>,
    pub reclaimed_bytes: u64,
}

/// Reclaims unreferenced `<store_root>/runtimes/<abi_hash>/<bundle_sha256>` directories
/// while preserving active/referenced hashes.
pub fn gc_runtime_store(
    store_root: &Path,
    referenced_hashes: &HashSet<String>,
) -> Result<RuntimeGcSummary, String> {
    let runtimes_root = store_root.join("runtimes");
    let mut summary = RuntimeGcSummary {
        preserved: Vec::new(),
        removed: Vec::new(),
        reclaimed_bytes: 0,
    };
    if !runtimes_root.is_dir() {
        return Ok(summary);
    }

    let mut abi_dirs: Vec<PathBuf> = fs::read_dir(&runtimes_root)
        .map_err(|e| format!("failed to read '{}': {e}", runtimes_root.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    abi_dirs.sort();

    for abi_dir in abi_dirs {
        let Some(abi_name) = abi_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let mut bundle_dirs: Vec<PathBuf> = fs::read_dir(&abi_dir)
            .map_err(|e| format!("failed to read '{}': {e}", abi_dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        bundle_dirs.sort();

        for bundle_dir in bundle_dirs {
            let Some(bundle_name) = bundle_dir.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if bundle_name.starts_with(".tmp-") {
                continue;
            }
            let composite = format!("{abi_name}/{bundle_name}");
            if referenced_hashes.contains(bundle_name) || referenced_hashes.contains(&composite) {
                summary.preserved.push(composite);
            } else {
                let bytes = dir_size_bytes(&bundle_dir);
                fs::remove_dir_all(&bundle_dir).map_err(|e| {
                    format!(
                        "failed to remove unreferenced runtime '{}': {e}",
                        bundle_dir.display()
                    )
                })?;
                summary.reclaimed_bytes = summary.reclaimed_bytes.saturating_add(bytes);
                summary.removed.push(composite);
            }
        }

        if fs::read_dir(&abi_dir)
            .map_err(|e| e.to_string())?
            .next()
            .is_none()
        {
            let _ = fs::remove_dir(&abi_dir);
        }
    }

    Ok(summary)
}

/// Fetches and SHA-256-verifies a `RuntimeDeps` entry into `<store_root>/runtimes/<abi_hash>/<bundle_sha256>`.
pub fn fetch_and_install_runtime(
    store_root: &Path,
    deps: &RuntimeDeps,
) -> Result<PathBuf, String> {
    deps.validate()?;
    let target_dir = store_root
        .join("runtimes")
        .join(&deps.abi_hash)
        .join(&deps.bundle_sha256);
    if target_dir.join(&deps.filename).is_file() {
        return Ok(target_dir);
    }

    let url = deps
        .url
        .as_deref()
        .ok_or_else(|| format!("runtime '{}/{}' missing and no url configured", deps.abi_hash, deps.bundle_sha256))?;
    let bytes = if let Some(path_str) = url.strip_prefix("file://") {
        fs::read(path_str).map_err(|e| format!("failed to read '{url}': {e}"))?
    } else if url.starts_with("http://") || url.starts_with("https://") {
        let out = Command::new("curl")
            .args(["-fsSL", url])
            .output()
            .map_err(|e| format!("failed to invoke curl for '{url}': {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "curl failed for '{url}': {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        out.stdout
    } else {
        return Err(format!("unsupported runtime fetch url '{url}'"));
    };

    let actual = sha256_hex(&bytes);
    if actual != deps.bundle_sha256 {
        return Err(format!(
            "runtime SHA-256 verification failed: expected '{}', computed '{actual}'",
            deps.bundle_sha256
        ));
    }

    let abi_parent = store_root.join("runtimes").join(&deps.abi_hash);
    create_private_dir_all(&abi_parent).map_err(|e| e.to_string())?;
    let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_dir = abi_parent.join(format!(
        ".tmp-{}-{}-{nonce:08x}",
        deps.bundle_sha256,
        std::process::id()
    ));
    create_private_dir(&tmp_dir).map_err(|e| e.to_string())?;

    let unpack: Result<(), String> = (|| {
        if bytes.len() >= 13 && &bytes[..8] == RUNTIME_ARCHIVE_MAGIC {
            unpack_cordis_archive(&bytes, &deps.abi_hash, &tmp_dir)?;
        } else {
            fs::write(tmp_dir.join(&deps.filename), &bytes).map_err(|e| e.to_string())?;
        }
        if !tmp_dir.join(&deps.filename).is_file() {
            return Err(format!(
                "runtime payload missing declared filename '{}'",
                deps.filename
            ));
        }
        Ok(())
    })();

    if let Err(err) = unpack {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err);
    }

    match fs::rename(&tmp_dir, &target_dir) {
        Ok(()) => Ok(target_dir),
        Err(_) if target_dir.join(&deps.filename).is_file() => {
            let _ = fs::remove_dir_all(&tmp_dir);
            Ok(target_dir)
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            Err(format!("failed to commit runtime into store: {e}"))
        }
    }
}

#[derive(Debug, Deserialize)]
struct ArchiveHeader {
    abi_hash: String,
    files: Vec<ArchiveFileEntry>,
}

#[derive(Debug, Deserialize)]
struct ArchiveFileEntry {
    name: String,
    len: usize,
}

fn unpack_cordis_archive(bytes: &[u8], expected_abi_hash: &str, dest_dir: &Path) -> Result<(), String> {
    if bytes[8] != RUNTIME_ARCHIVE_VERSION {
        return Err(format!("unsupported runtime archive version {}", bytes[8]));
    }
    let header_len = u32::from_le_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]) as usize;
    let header_end = 13usize
        .checked_add(header_len)
        .ok_or_else(|| "archive header length overflow".to_owned())?;
    if header_end > bytes.len() {
        return Err("truncated runtime archive header".to_owned());
    }
    let header: ArchiveHeader = serde_json::from_slice(&bytes[13..header_end])
        .map_err(|e| format!("malformed runtime archive header: {e}"))?;
    if header.abi_hash != expected_abi_hash {
        return Err(format!(
            "archive abi_hash '{}' does not match expected '{expected_abi_hash}'",
            header.abi_hash
        ));
    }
    let mut cursor = header_end;
    for entry in header.files {
        validate_safe_rel_path(&entry.name)?;
        let end = cursor
            .checked_add(entry.len)
            .ok_or_else(|| "archive entry length overflow".to_owned())?;
        if end > bytes.len() {
            return Err(format!("truncated archive entry '{}'", entry.name));
        }
        let target = dest_dir.join(&entry.name);
        if let Some(parent) = target.parent() {
            create_private_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(&target, &bytes[cursor..end]).map_err(|e| e.to_string())?;
        cursor = end;
    }
    if cursor != bytes.len() {
        return Err("trailing bytes in runtime archive".to_owned());
    }
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn validate_hex(value: &str, expected_len: usize, field: &str) -> Result<(), String> {
    if value.len() != expected_len
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(format!(
            "invalid {field} '{value}': expected {expected_len} lowercase hex characters"
        ));
    }
    Ok(())
}

fn validate_single_filename(name: &str, field: &str) -> Result<(), String> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
    {
        return Err(format!("invalid {field} '{name}': must be a single safe filename"));
    }
    Ok(())
}

fn validate_safe_rel_path(rel: &str) -> Result<(), String> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return Err(format!("unsafe archive path '{rel}'"));
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!("absolute archive path '{rel}' forbidden"));
    }
    for comp in path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(format!("traversal component in archive path '{rel}' forbidden"));
        }
    }
    Ok(())
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}
