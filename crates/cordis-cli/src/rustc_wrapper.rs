//! Graph-wide `RUSTC_WRAPPER` argument rewriting for `--shared-runtime` and `--shared-std`.
//!
//! Consumes [`cordis_bundle::SdkMetaManifest`] directly without duplicating
//! `RuntimeStore`, `RuntimeArchive`, or `RuntimeDeps`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use cordis_bundle::SdkMetaManifest;
use serde::{Deserialize, Serialize};

/// Environment variable pointing to the serialized [`RustcWrapperConfig`] JSON file.
pub const ENV_RUSTC_WRAPPER_CONFIG: &str = "CORDIS_RUSTC_WRAPPER_CONFIG";
/// Environment variable set to `"1"` when Cargo invokes `cordis` as `RUSTC_WRAPPER`.
pub const ENV_RUSTC_WRAPPER_ACTIVE: &str = "CORDIS_RUSTC_WRAPPER_ACTIVE";

/// Shared native runtime linkage mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SharedRuntimeMode {
    /// Share both `libstd` and the `cordis-plugin-sdk` dylib across the entire Cargo graph.
    SharedRuntime,
    /// Share only `libstd` via `-C prefer-dynamic`.
    SharedStd,
}

/// Configuration passed via `CORDIS_RUSTC_WRAPPER_CONFIG` to `cordis` running as `RUSTC_WRAPPER`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RustcWrapperConfig {
    /// Linkage mode (`shared-runtime` or `shared-std`).
    pub mode: SharedRuntimeMode,
    /// Runtime store entry directory containing shared dylibs.
    pub store_dir: PathBuf,
    /// `(host_triple, target_triple)`-keyed `sdk-meta` directory containing rlibs and proc-macros.
    pub sdk_meta_dir: PathBuf,
    /// Validated `sdk-meta/manifest.json` (mandatory in `SharedRuntime` mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<SdkMetaManifest>,
    /// Target triple being built; when set, rustc invocations without a matching
    /// `--target` (i.e. host build scripts, proc-macros, and their rlib dependencies)
    /// are passed through untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_triple: Option<String>,
}

/// Rewrites `rustc` CLI arguments across the entire Cargo build graph for
/// `--shared-runtime` / `--shared-std`.
pub fn rewrite_rustc_args(args: &[String], config: &RustcWrapperConfig) -> Vec<String> {
    if should_skip_rustc_invocation(args, config.target_triple.as_deref()) {
        return args.to_vec();
    }

    let mut extern_map: BTreeMap<String, PathBuf> = BTreeMap::new();
    if config.mode == SharedRuntimeMode::SharedRuntime
        && let Some(ref manifest) = config.manifest
    {
        for entry in &manifest.crates {
            let resolved = match entry.kind.as_str() {
                "dylib" => config.store_dir.join(entry.artifact_filename.as_path()),
                "rlib" | "proc-macro" => {
                    config.sdk_meta_dir.join(entry.artifact_filename.as_path())
                }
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

        if arg == "--extern"
            && let Some(spec) = args.get(i + 1)
        {
            out.push(arg.clone());
            out.push(rewrite_extern_spec(spec, &extern_map));
            i += 2;
            continue;
        }
        if let Some(spec) = arg.strip_prefix("--extern=") {
            out.push(format!(
                "--extern={}",
                rewrite_extern_spec(spec, &extern_map)
            ));
            i += 1;
            continue;
        }

        out.push(arg.clone());
        i += 1;
    }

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

fn should_skip_rustc_invocation(args: &[String], expected_target: Option<&str>) -> bool {
    let mut seen_target: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-vV" | "-V" | "--version" | "--print") || arg.starts_with("--print=") {
            return true;
        }
        if arg == "--target"
            && let Some(t) = args.get(i + 1)
        {
            seen_target = Some(t.as_str());
            i += 2;
            continue;
        }
        if let Some(t) = arg.strip_prefix("--target=") {
            seen_target = Some(t);
            i += 1;
            continue;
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
    if let Some(expected) = expected_target
        && seen_target != Some(expected)
    {
        return true;
    }
    false
}

fn rewrite_extern_spec(spec: &str, extern_map: &BTreeMap<String, PathBuf>) -> String {
    let Some((lhs, _old_path)) = spec.split_once('=') else {
        return spec.to_owned();
    };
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

    let final_args = if let Some(cfg_path) = std::env::var_os(ENV_RUSTC_WRAPPER_CONFIG)
        && !cfg_path.is_empty()
    {
        let cfg_path_ref = std::path::Path::new(&cfg_path);
        let raw = cordis_bundle::safe_fs::read_regular_file_utf8_bounded(
            cfg_path_ref,
            cordis_bundle::MAX_BUNDLE_MANIFEST_BYTES,
            cordis_bundle::safe_fs::SymlinkPolicy::NoFollow,
        )
        .map_err(|e| {
            format!(
                "failed to read {ENV_RUSTC_WRAPPER_CONFIG} '{}': {e}",
                cfg_path_ref.display()
            )
        })?;
        let config: RustcWrapperConfig = serde_json::from_str(&raw).map_err(|e| {
            format!(
                "invalid {ENV_RUSTC_WRAPPER_CONFIG} JSON '{}': {e}",
                cfg_path_ref.display()
            )
        })?;
        rewrite_rustc_args(raw_args, &config)
    } else {
        raw_args.to_vec()
    };

    let status = Command::new(rustc)
        .args(&final_args)
        .env_remove(ENV_RUSTC_WRAPPER_ACTIVE)
        .status()
        .map_err(|e| format!("failed to execute rustc '{rustc}': {e}"))?;

    let code = status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1);
    Ok(ExitCode::from(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cordis_bundle::{
        AbiHashInputs, SafeRelPath, SdkMetaCrateEntry, Sha256Digest, TargetTriple,
    };

    fn sample_manifest() -> SdkMetaManifest {
        let host = TargetTriple::parse("x86_64-unknown-linux-gnu").unwrap();
        let abi_hash = AbiHashInputs {
            rustc_version: "rustc 1.98.1".to_owned(),
            std_svh: "deadbeef12345678".to_owned(),
            target_triple: host.clone(),
            panic_mode: "unwind".to_owned(),
        }
        .compute_abi_hash();
        SdkMetaManifest {
            host_triple: host.clone(),
            target_triple: host,
            abi_hash: abi_hash.clone(),
            bundle_sha256: Sha256Digest::parse_hex(&"b".repeat(64)).unwrap(),
            rustc_version: "rustc 1.98.1".to_owned(),
            std_soname: "libstd-deadbeef12345678.so".to_owned(),
            sdk_soname: Some(format!("libcordis_plugin_sdk-{abi_hash}.so")),
            sdk_import_lib: Some(
                SafeRelPath::parse_single_filename(&format!(
                    "cordis_plugin_sdk_{abi_hash}.dll.lib"
                ))
                .unwrap(),
            ),
            crates: vec![
                SdkMetaCrateEntry {
                    crate_name: "cordis_plugin_sdk".to_owned(),
                    kind: "dylib".to_owned(),
                    version: "0.6.1".to_owned(),
                    features: vec!["shared-runtime".to_owned()],
                    artifact_filename: SafeRelPath::parse_single_filename(&format!(
                        "libcordis_plugin_sdk-{abi_hash}.so"
                    ))
                    .unwrap(),
                },
                SdkMetaCrateEntry {
                    crate_name: "serde".to_owned(),
                    kind: "rlib".to_owned(),
                    version: "1.0.219".to_owned(),
                    features: vec!["derive".to_owned()],
                    artifact_filename: SafeRelPath::parse_single_filename("libserde-11223344.rlib")
                        .unwrap(),
                },
                SdkMetaCrateEntry {
                    crate_name: "cordis_plugin_macros".to_owned(),
                    kind: "proc-macro".to_owned(),
                    version: "0.6.1".to_owned(),
                    features: vec![],
                    artifact_filename: SafeRelPath::parse_single_filename(
                        "libcordis_plugin_macros-55667788.so",
                    )
                    .unwrap(),
                },
            ],
        }
    }

    #[test]
    fn rewrites_target_and_proc_macro_externs_and_injects_dual_search_paths() {
        let manifest = sample_manifest();
        let store_dir = PathBuf::from("/opt/cordis/runtimes/0123456789abcdef/bbb");
        let sdk_meta_dir =
            store_dir.join("sdk-meta/x86_64-unknown-linux-gnu__x86_64-unknown-linux-gnu");
        let cfg = RustcWrapperConfig {
            mode: SharedRuntimeMode::SharedRuntime,
            store_dir: store_dir.clone(),
            sdk_meta_dir: sdk_meta_dir.clone(),
            manifest: Some(manifest.clone()),
            target_triple: None,
        };

        let raw_args: Vec<String> = vec![
            "--crate-name",
            "my_plugin",
            "--crate-type",
            "cdylib",
            "--extern",
            "cordis_plugin_sdk=/tmp/target/deps/libcordis_plugin_sdk-old.rlib",
            "--extern",
            "noprelude:serde=/tmp/target/deps/libserde-old.rlib",
            "--extern=cordis_plugin_macros=/tmp/target/deps/libcordis_plugin_macros-old.so",
            "--extern",
            "uuid=/tmp/target/deps/libuuid-keep.rlib",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let rewritten = rewrite_rustc_args(&raw_args, &cfg);
        assert!(rewritten.contains(&format!(
            "cordis_plugin_sdk={}/libcordis_plugin_sdk-{}.so",
            store_dir.display(),
            manifest.abi_hash
        )));
        assert!(rewritten.contains(&format!(
            "noprelude:serde={}/libserde-11223344.rlib",
            sdk_meta_dir.display()
        )));
        assert!(rewritten.contains(&format!(
            "--extern=cordis_plugin_macros={}/libcordis_plugin_macros-55667788.so",
            sdk_meta_dir.display()
        )));
        assert!(rewritten.contains(&"uuid=/tmp/target/deps/libuuid-keep.rlib".to_owned()));
        assert!(rewritten.contains(&format!("dependency={}", sdk_meta_dir.display())));
        assert!(rewritten.contains(&format!("dependency={}", store_dir.display())));
        assert_eq!(
            rewritten
                .iter()
                .filter(|a| a.as_str() == "prefer-dynamic")
                .count(),
            1
        );
    }

    #[test]
    fn skips_build_scripts_and_proc_macro_builds_and_injects_macos_rpath() {
        let manifest = sample_manifest();
        let cfg = RustcWrapperConfig {
            mode: SharedRuntimeMode::SharedRuntime,
            store_dir: PathBuf::from("/store"),
            sdk_meta_dir: PathBuf::from("/store/sdk-meta"),
            manifest: Some(manifest),
            target_triple: None,
        };

        let build_rs: Vec<String> = vec![
            "--crate-name",
            "build_script_build",
            "--extern",
            "serde=/old/libserde.rlib",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(rewrite_rustc_args(&build_rs, &cfg), build_rs);

        let macos_cdylib: Vec<String> = vec![
            "--crate-name",
            "my_plugin",
            "--crate-type",
            "cdylib",
            "--target",
            "aarch64-apple-darwin",
            "-C",
            "prefer-dynamic",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let out = rewrite_rustc_args(&macos_cdylib, &cfg);
        assert!(out.contains(&"link-arg=-Wl,-rpath,@loader_path".to_owned()));
        assert_eq!(
            out.iter()
                .filter(|a| a.as_str() == "prefer-dynamic")
                .count(),
            1
        );
    }
}
