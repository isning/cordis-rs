//! `cordis build` — compile and/or package a Cordis plugin into a canonical `cordis.bundle.json`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use cordis_bundle::{
    ArtifactEntry, ArtifactKind, BUNDLE_SCHEMA_VERSION, BundleManifest, DEFAULT_HOST_COMPAT,
    HostCompatReq, MAX_BUNDLE_ARTIFACT_BYTES, MAX_BUNDLE_MANIFEST_BYTES, RuntimeDeps, RuntimeStore,
    SafeRelPath, SdkMetaManifest, Sha256Digest, TargetTriple, safe_fs, validate_abi_for_target,
    validate_abi_hash,
};

use crate::cmd::{
    PluginManifestFile, default_runtime_store_root, load_manifest, probe_regular_file_nofollow,
    split_long_flag, take_opt_value, validate_plugin_manifest,
};
use crate::rustc_wrapper::{
    ENV_RUSTC_WRAPPER_ACTIVE, ENV_RUSTC_WRAPPER_CONFIG, RustcWrapperConfig, SharedRuntimeMode,
};
use crate::tls_audit;
use crate::wasm_config::WasmBuildConfig;

/// Prints usage help for `cordis build`.
pub fn print_help() {
    println!(
        "\
cordis build — compile and package a Cordis plugin bundle

USAGE:
    cordis build [project-dir] [OPTIONS]

OPTIONS:
        --manifest <path>              Project directory or cordis.plugin.json path
        --target <wasm|native>         Artifact target (default: wasm)
        --abi <abi>                    ABI identifier (default: wasm-component-v1 or stabby-v1/c-abi-v1)
        --target-triple <triple>       Override target triple (default: wasm32-wasip2 or host)
        --release                      Build with --release profile
    -o, --out <dir>                    Bundle output directory (default: <project-dir>/dist)
        --artifact <path>              Package an existing compiled artifact without invoking cargo/make
        --host-compat <req>            Host SemVer compatibility requirement (default: {DEFAULT_HOST_COMPAT})
        --shared-runtime               Link native plugin against shared libstd + cordis-plugin-sdk dylib
        --shared-std                   Link native plugin against shared libstd only (-C prefer-dynamic)
        --runtime-store <dir>          Shared runtime store root (default: $CORDIS_RUNTIME_STORE or ~/.cordis/runtime-store)
        --abi-hash <16-hex>            Shared runtime ABI hash
        --bundle-sha256 <64-hex>       Shared runtime archive SHA-256
        --std-soname <name>            Shared libstd SONAME (required for --shared-std without sdk-meta)
        --std-filename <name>          Shared libstd filename inside runtime store
        --sdk-soname <name>            Shared cordis-plugin-sdk SONAME override
        --sdk-filename <name>          Shared cordis-plugin-sdk filename override
        --runtime-url <url>            Optional runtime_deps fetch URL recorded in bundle manifest
        --wasm-stack-size <bytes>      Wasm guest stack cap (default: 32768)
        --wasm-opt-level <level>       Wasm opt-level (default: z)
        --wasm-max-memory <bytes>      Wasm linear memory cap in bytes (default: 2097152)
        --cache-compiled-module        Hint host to cache compiled .cwasm artifact on load
        --cwasm-cache-subdir <rel>     Confined relative subdir for host .cwasm cache
        --hibernatable                 Mark Wasm plugin as supporting idle Store hibernation
    -h, --help                         Print this help message"
    );
}

#[derive(Default)]
struct SharedRuntimeOptions {
    mode: Option<SharedRuntimeMode>,
    store_root: Option<PathBuf>,
    abi_hash: Option<String>,
    bundle_sha256: Option<String>,
    std_soname: Option<String>,
    std_filename: Option<String>,
    sdk_soname: Option<String>,
    sdk_filename: Option<String>,
    runtime_url: Option<String>,
}

/// Executes `cordis build`.
pub fn run(args: &[String]) -> Result<(), String> {
    let mut project_dir: Option<PathBuf> = None;
    let mut target = ArtifactKind::Wasm;
    let mut abi_override: Option<String> = None;
    let mut target_triple_override: Option<String> = None;
    let mut release = false;
    let mut seal = false;
    let mut out_dir: Option<PathBuf> = None;
    let mut prebuilt_artifact: Option<PathBuf> = None;
    let mut host_compat_raw = DEFAULT_HOST_COMPAT.to_owned();
    let mut host_compat_explicit = false;
    let mut wasm_cfg = WasmBuildConfig::default();
    let mut shared = SharedRuntimeOptions::default();
    let mut end_of_opts = false;

    let mut i = 0;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if end_of_opts {
            if project_dir.is_some() {
                return Err(format!("unexpected extra argument '{}'", args[i]));
            }
            project_dir = Some(PathBuf::from(&args[i]));
            i += 1;
            continue;
        }
        let (flag, inline) = split_long_flag(&args[i]);
        if wasm_cfg.try_parse_flag(flag, inline, args, &mut i)? {
            i += 1;
            continue;
        }
        match flag {
            "-h" | "--help" if inline.is_none() => {
                print_help();
                return Ok(());
            }
            "--manifest" => {
                project_dir = Some(PathBuf::from(take_opt_value(
                    args,
                    &mut i,
                    inline,
                    "--manifest",
                )?));
            }
            "--target" => {
                let raw = take_opt_value(args, &mut i, inline, "--target")?;
                target = match raw.as_str() {
                    "wasm" => ArtifactKind::Wasm,
                    "native" => ArtifactKind::Native,
                    other => {
                        return Err(format!(
                            "unsupported --target '{other}' (expected 'wasm' or 'native')"
                        ));
                    }
                };
            }
            "--abi" => {
                abi_override = Some(take_opt_value(args, &mut i, inline, "--abi")?);
            }
            "--target-triple" => {
                target_triple_override =
                    Some(take_opt_value(args, &mut i, inline, "--target-triple")?);
            }
            "--release" if inline.is_none() => release = true,
            "--seal" if inline.is_none() => seal = true,
            "-o" | "--out" => {
                out_dir = Some(PathBuf::from(take_opt_value(
                    args, &mut i, inline, "--out",
                )?));
            }
            "--artifact" => {
                prebuilt_artifact = Some(PathBuf::from(take_opt_value(
                    args,
                    &mut i,
                    inline,
                    "--artifact",
                )?));
            }
            "--host-compat" => {
                host_compat_raw = take_opt_value(args, &mut i, inline, "--host-compat")?;
                host_compat_explicit = true;
            }
            "--shared-runtime" if inline.is_none() => {
                if shared.mode == Some(SharedRuntimeMode::SharedStd) {
                    return Err(
                        "--shared-runtime and --shared-std are mutually exclusive".to_owned()
                    );
                }
                shared.mode = Some(SharedRuntimeMode::SharedRuntime);
            }
            "--shared-std" if inline.is_none() => {
                if shared.mode == Some(SharedRuntimeMode::SharedRuntime) {
                    return Err(
                        "--shared-runtime and --shared-std are mutually exclusive".to_owned()
                    );
                }
                shared.mode = Some(SharedRuntimeMode::SharedStd);
            }
            "--runtime-store" => {
                shared.store_root = Some(PathBuf::from(take_opt_value(
                    args,
                    &mut i,
                    inline,
                    "--runtime-store",
                )?));
            }
            "--abi-hash" => {
                shared.abi_hash = Some(take_opt_value(args, &mut i, inline, "--abi-hash")?);
            }
            "--bundle-sha256" => {
                shared.bundle_sha256 =
                    Some(take_opt_value(args, &mut i, inline, "--bundle-sha256")?);
            }
            "--std-soname" => {
                shared.std_soname = Some(take_opt_value(args, &mut i, inline, "--std-soname")?);
            }
            "--std-filename" => {
                shared.std_filename = Some(take_opt_value(args, &mut i, inline, "--std-filename")?);
            }
            "--sdk-soname" => {
                shared.sdk_soname = Some(take_opt_value(args, &mut i, inline, "--sdk-soname")?);
            }
            "--sdk-filename" => {
                shared.sdk_filename = Some(take_opt_value(args, &mut i, inline, "--sdk-filename")?);
            }
            "--runtime-url" => {
                shared.runtime_url = Some(take_opt_value(args, &mut i, inline, "--runtime-url")?);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{}'", args[i]));
            }
            other => {
                if project_dir.is_some() {
                    return Err(format!("unexpected extra argument '{other}'"));
                }
                project_dir = Some(PathBuf::from(other));
            }
        }
        i += 1;
    }

    if target == ArtifactKind::Wasm && shared.mode.is_some() {
        return Err(
            "--shared-runtime / --shared-std are only valid with --target native".to_owned(),
        );
    }

    let project_dir = project_dir.unwrap_or_else(|| PathBuf::from("."));
    let manifest_path = if probe_regular_file_nofollow(&project_dir)? {
        project_dir.clone()
    } else {
        project_dir.join("cordis.plugin.json")
    };
    let manifest_root = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let manifest = load_manifest(&manifest_path)?;
    validate_plugin_manifest(&manifest)?;
    let host_compat = HostCompatReq::parse(&host_compat_raw)
        .map_err(|e| format!("invalid --host-compat '{host_compat_raw}': {e}"))?;

    if target == ArtifactKind::Wasm {
        wasm_cfg.validate()?;
    }

    let is_rust_project = probe_regular_file_nofollow(&manifest_root.join("Cargo.toml"))?;
    let is_c_project =
        !is_rust_project && probe_regular_file_nofollow(&manifest_root.join("Makefile"))?;

    let host_triple = detect_host_triple(prebuilt_artifact.is_none() && is_rust_project);
    let target_triple = match target_triple_override {
        Some(raw) => TargetTriple::parse(&raw)
            .map_err(|e| format!("invalid --target-triple '{raw}': {e}"))?,
        None => match target {
            ArtifactKind::Wasm => TargetTriple::parse("wasm32-wasip2")
                .map_err(|e| format!("internal wasm32-wasip2 triple error: {e}"))?,
            ArtifactKind::Native => host_triple.clone(),
        },
    };

    let abi = match abi_override {
        Some(a) => a,
        None => match target {
            ArtifactKind::Wasm => "wasm-component-v1".to_owned(),
            ArtifactKind::Native if is_c_project => "c-abi-v1".to_owned(),
            ArtifactKind::Native => "stabby-v1".to_owned(),
        },
    };
    validate_abi_for_target(target, &abi, &target_triple).map_err(|e| e.to_string())?;

    if prebuilt_artifact.is_none()
        && is_rust_project
        && target == ArtifactKind::Wasm
        && abi == "core-wasm-v1"
    {
        return Err(
            "Rust Wasm builds produce 'wasm-component-v1'; pass --artifact <path> to package a pre-built 'core-wasm-v1' module"
                .to_owned(),
        );
    }

    let (wrapper_cfg, runtime_deps) = if let Some(mode) = shared.mode {
        let resolved = resolve_shared_runtime(mode, &shared, &host_triple, &target_triple)?;
        (Some(resolved.0), Some(resolved.1))
    } else {
        (None, None)
    };

    let artifact_src = match prebuilt_artifact {
        Some(path) => path,
        None if is_rust_project => compile_rust_artifact(&RustCompileRequest {
            project_dir: manifest_root,
            manifest: &manifest,
            target,
            host_triple: &host_triple,
            target_triple: &target_triple,
            release,
            wasm_cfg: &wasm_cfg,
            wrapper_cfg: wrapper_cfg.as_ref(),
        })?,
        None if is_c_project => compile_c_artifact(manifest_root, target, &target_triple)?,
        None => {
            return Err(format!(
                "no Cargo.toml or Makefile found in '{}' (pass --artifact <path> to package a pre-built binary)",
                manifest_root.display()
            ));
        }
    };

    let artifact_bytes = safe_fs::read_regular_file_bounded(
        &artifact_src,
        MAX_BUNDLE_ARTIFACT_BYTES,
        safe_fs::SymlinkPolicy::NoFollow,
    )
    .map_err(|e| format!("failed to read artifact '{}': {e}", artifact_src.display()))?;

    if target == ArtifactKind::Native && shared.mode.is_some() {
        tls_audit::audit_binary_bytes(&artifact_bytes).map_err(|e| {
            format!(
                "TLS safety audit failed for shared native artifact '{}': {e}",
                artifact_src.display()
            )
        })?;
    }

    let out_dir = out_dir.unwrap_or_else(|| manifest_root.join("dist"));
    fs::create_dir_all(&out_dir).map_err(|e| {
        format!(
            "failed to create output directory '{}': {e}",
            out_dir.display()
        )
    })?;
    let target_sub = target.as_str();
    let target_rel_dir = SafeRelPath::parse(&format!(
        "artifacts/{target_sub}/{}",
        target_triple.as_str()
    ))
    .map_err(|e| format!("invalid artifact subdir: {e}"))?;
    let artifact_dir = safe_fs::mkdir_confined(&out_dir, &target_rel_dir).map_err(|e| {
        format!(
            "failed to create confined artifact directory under '{}': {e}",
            out_dir.display()
        )
    })?;

    let bundle_path = out_dir.join("cordis.bundle.json");
    if let Ok(meta) = fs::symlink_metadata(&bundle_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to read or overwrite symlinked bundle manifest '{}'",
            bundle_path.display()
        ));
    }

    let artifact_filename = artifact_src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid artifact filename '{}'", artifact_src.display()))?;
    let single_name = SafeRelPath::parse_single_filename(artifact_filename)
        .map_err(|e| format!("unsafe artifact filename '{artifact_filename}': {e}"))?;
    let artifact_rel = SafeRelPath::parse(&format!(
        "artifacts/{target_sub}/{}/{single_name}",
        target_triple.as_str()
    ))
    .map_err(|e| format!("unsafe artifact relative path: {e}"))?;

    let artifact_dest = artifact_dir.join(single_name.as_path());
    let artifact_mode = match target {
        ArtifactKind::Native => 0o755,
        ArtifactKind::Wasm => 0o644,
    };
    write_atomic(&artifact_dest, &artifact_bytes, artifact_mode)?;

    // Copy confined locales directory into bundle output when present.
    if let Some(ref locales_rel) = manifest.locales {
        copy_locales_into_bundle(manifest_root, &out_dir, locales_rel)?;
    }

    let artifact_digest = if release || seal {
        Some(cordis_bundle::sha256_of(&artifact_bytes))
    } else {
        None
    };
    let new_entry = ArtifactEntry {
        kind: target,
        abi: abi.clone(),
        triple: target_triple.clone(),
        entry: artifact_rel,
        artifact_digest,
        required_caps: Vec::new(),
        runtime_deps,
    };
    new_entry.validate().map_err(|e| e.to_string())?;

    let mut bundle = if probe_regular_file_nofollow(&bundle_path)? {
        let existing_bytes = safe_fs::read_regular_file_bounded(
            &bundle_path,
            MAX_BUNDLE_MANIFEST_BYTES,
            safe_fs::SymlinkPolicy::NoFollow,
        )
        .map_err(|e| {
            format!(
                "failed to read existing bundle '{}': {e}",
                bundle_path.display()
            )
        })?;
        let mut existing: BundleManifest =
            serde_json::from_slice(&existing_bytes).map_err(|e| {
                format!(
                    "failed to parse existing bundle '{}': {e}",
                    bundle_path.display()
                )
            })?;
        if existing.plugin_id == manifest.plugin_id {
            existing.version = manifest.version.clone();
            if host_compat_explicit {
                existing.host_compat = host_compat;
            }
            existing.locales = manifest.locales.clone();
            existing.permissions = manifest.permissions.clone();
            existing
        } else {
            BundleManifest {
                bundle_schema: BUNDLE_SCHEMA_VERSION,
                plugin_id: manifest.plugin_id.clone(),
                version: manifest.version.clone(),
                host_compat,
                locales: manifest.locales.clone(),
                permissions: manifest.permissions.clone(),
                artifacts: Vec::new(),
                extensions: BTreeMap::new(),
            }
        }
    } else {
        BundleManifest {
            bundle_schema: BUNDLE_SCHEMA_VERSION,
            plugin_id: manifest.plugin_id.clone(),
            version: manifest.version.clone(),
            host_compat,
            locales: manifest.locales.clone(),
            permissions: manifest.permissions.clone(),
            artifacts: Vec::new(),
            extensions: BTreeMap::new(),
        }
    };

    bundle.upsert_artifact(new_entry);

    if target == ArtifactKind::Wasm {
        bundle
            .set_wasm_extension(&wasm_cfg.to_bundle_extension())
            .map_err(|e| format!("failed to set wasm extension: {e}"))?;
    }

    bundle.validate().map_err(|e| e.to_string())?;

    let bundle_json = serde_json::to_string_pretty(&bundle)
        .map_err(|e| format!("failed to serialize cordis.bundle.json: {e}"))?;
    write_atomic(&bundle_path, format!("{bundle_json}\n").as_bytes(), 0o644)?;

    println!(
        "Built bundle '{}' ({} / {}) -> {} ({})",
        bundle.plugin_id,
        target_triple,
        abi,
        bundle_path.display(),
        artifact_digest.map_or_else(|| "unsealed".to_owned(), |d| d.to_string())
    );
    Ok(())
}

fn copy_locales_into_bundle(
    manifest_root: &Path,
    out_dir: &Path,
    locales_rel: &SafeRelPath,
) -> Result<(), String> {
    let raw_locales = manifest_root.join(locales_rel.as_path());
    let root_dir = safe_fs::ConfinedDir::open_root(manifest_root).map_err(|err| {
        format!(
            "unsafe manifest root directory '{}': {err}",
            manifest_root.display()
        )
    })?;
    let src_dir = match root_dir.open_subdir(locales_rel) {
        Ok(dir) => dir,
        Err(safe_fs::SafeFsError::Io { ref source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(());
        }
        Err(err) => {
            return Err(format!(
                "unsafe locales directory '{}': {err}",
                raw_locales.display()
            ));
        }
    };
    let dst_dir = safe_fs::mkdir_confined(out_dir, locales_rel).map_err(|e| {
        format!(
            "failed to create confined locales directory '{}' under '{}': {e}",
            locales_rel,
            out_dir.display()
        )
    })?;
    let names = src_dir.read_entry_names().map_err(|e| {
        format!(
            "failed to read locales directory '{}': {e}",
            src_dir.root().display()
        )
    })?;
    for name in names {
        if !name.ends_with(".json") {
            continue;
        }
        let rel_file = SafeRelPath::parse_single_filename(&name).map_err(|e| {
            format!(
                "invalid locale filename '{name}' in '{}': {e}",
                locales_rel.as_str()
            )
        })?;
        let bytes = src_dir
            .read_file_bounded(&rel_file, MAX_BUNDLE_MANIFEST_BYTES)
            .map_err(|e| {
                format!(
                    "failed to read confined locale file '{}': {e}",
                    src_dir.root().join(rel_file.as_path()).display()
                )
            })?;
        write_atomic(&dst_dir.join(rel_file.as_path()), &bytes, 0o644)?;
    }
    Ok(())
}

fn detect_host_triple(query_rustc: bool) -> TargetTriple {
    if query_rustc
        && let Ok(out) = Command::new("rustc").arg("-vV").output()
        && out.status.success()
        && let Ok(stdout) = String::from_utf8(out.stdout)
    {
        for line in stdout.lines() {
            if let Some(host) = line.strip_prefix("host:")
                && let Ok(triple) = TargetTriple::parse(host.trim())
            {
                return triple;
            }
        }
    }
    TargetTriple::host()
}

fn resolve_shared_runtime(
    mode: SharedRuntimeMode,
    opts: &SharedRuntimeOptions,
    host_triple: &TargetTriple,
    target_triple: &TargetTriple,
) -> Result<(RustcWrapperConfig, RuntimeDeps), String> {
    let raw_store_root = opts
        .store_root
        .clone()
        .unwrap_or_else(default_runtime_store_root);
    let store_root = if raw_store_root.is_absolute() {
        raw_store_root
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to resolve current directory for runtime store: {e}"))?
            .join(raw_store_root)
    };
    let store = RuntimeStore::new(&store_root);

    let (abi_hash, bundle_sha256, discovered_meta) =
        if opts.abi_hash.is_none() && opts.bundle_sha256.is_none() {
            let (abi, sha, meta, _dir) = store
                .discover_unique_sdk_meta(host_triple, target_triple)
                .map_err(|e| e.to_string())?;
            (abi, sha, Some(meta))
        } else {
            let abi_hash = opts.abi_hash.clone().ok_or_else(|| {
                format!(
                    "--{} requires --abi-hash <16-hex> (runtime metadata is never fabricated)",
                    match mode {
                        SharedRuntimeMode::SharedRuntime => "shared-runtime",
                        SharedRuntimeMode::SharedStd => "shared-std",
                    }
                )
            })?;
            validate_abi_hash(&abi_hash)
                .map_err(|e| format!("invalid --abi-hash '{abi_hash}': {e}"))?;

            let bundle_sha256_raw = opts.bundle_sha256.clone().ok_or_else(|| {
                format!(
                    "--{} requires --bundle-sha256 <64-hex> (runtime metadata is never fabricated)",
                    match mode {
                        SharedRuntimeMode::SharedRuntime => "shared-runtime",
                        SharedRuntimeMode::SharedStd => "shared-std",
                    }
                )
            })?;
            let bundle_sha256 = Sha256Digest::parse_hex(&bundle_sha256_raw)
                .map_err(|e| format!("invalid --bundle-sha256 '{bundle_sha256_raw}': {e}"))?;
            (abi_hash, bundle_sha256, None)
        };

    let store_dir = store.runtime_dir(&abi_hash, &bundle_sha256);
    let sdk_meta_dir = store.sdk_meta_dir(&abi_hash, &bundle_sha256, host_triple, target_triple);
    let sdk_meta_manifest_path = sdk_meta_dir.join("manifest.json");

    let loaded_meta: Option<SdkMetaManifest> = if discovered_meta.is_some() {
        discovered_meta
    } else if probe_regular_file_nofollow(&sdk_meta_manifest_path)? {
        let bytes = safe_fs::read_regular_file_bounded(
            &sdk_meta_manifest_path,
            MAX_BUNDLE_MANIFEST_BYTES,
            safe_fs::SymlinkPolicy::NoFollow,
        )
        .map_err(|e| {
            format!(
                "failed to read sdk-meta manifest '{}': {e}",
                sdk_meta_manifest_path.display()
            )
        })?;
        let meta: SdkMetaManifest = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "failed to parse sdk-meta manifest '{}': {e}",
                sdk_meta_manifest_path.display()
            )
        })?;
        meta.validate_for_host(host_triple)
            .map_err(|e| format!("sdk-meta manifest host check failed: {e}"))?;
        if meta.target_triple != *target_triple {
            return Err(format!(
                "sdk-meta target_triple mismatch: manifest has '{}', build targets '{}'",
                meta.target_triple, target_triple
            ));
        }
        if meta.abi_hash != abi_hash {
            return Err(format!(
                "sdk-meta abi_hash mismatch: manifest has '{}', CLI passed '{}'",
                meta.abi_hash, abi_hash
            ));
        }
        if meta.bundle_sha256 != bundle_sha256 {
            return Err(format!(
                "sdk-meta bundle_sha256 mismatch: manifest has '{}', CLI passed '{}'",
                meta.bundle_sha256.as_hex(),
                bundle_sha256.as_hex()
            ));
        }
        Some(meta)
    } else {
        None
    };

    if mode == SharedRuntimeMode::SharedRuntime && loaded_meta.is_none() {
        return Err(format!(
            "--shared-runtime requires a valid sdk-meta manifest at '{}' (refusing to silently fall back to --shared-std)",
            sdk_meta_manifest_path.display()
        ));
    }

    let std_soname = opts
        .std_soname
        .clone()
        .or_else(|| loaded_meta.as_ref().map(|m| m.std_soname.clone()))
        .ok_or_else(|| {
            "missing shared libstd SONAME: pass --std-soname <name> or install sdk-meta/manifest.json"
                .to_owned()
        })?;
    let std_filename_raw = opts
        .std_filename
        .clone()
        .unwrap_or_else(|| std_soname.clone());
    let std_filename = SafeRelPath::parse_single_filename(&std_filename_raw)
        .map_err(|e| format!("invalid --std-filename '{std_filename_raw}': {e}"))?;

    let (sdk_soname, sdk_filename) = match mode {
        SharedRuntimeMode::SharedRuntime => {
            let meta = loaded_meta.as_ref().expect("checked above");
            let soname = opts
                .sdk_soname
                .clone()
                .or_else(|| meta.sdk_soname.clone())
                .ok_or_else(|| {
                    "sdk-meta manifest is missing sdk_soname for --shared-runtime".to_owned()
                })?;
            let filename_raw = opts.sdk_filename.clone().unwrap_or_else(|| {
                meta.crates
                    .iter()
                    .find(|c| c.crate_name == "cordis_plugin_sdk" && c.kind == "dylib")
                    .map(|c| c.artifact_filename.as_str().to_owned())
                    .unwrap_or_else(|| soname.clone())
            });
            let filename = SafeRelPath::parse_single_filename(&filename_raw)
                .map_err(|e| format!("invalid --sdk-filename '{filename_raw}': {e}"))?;
            (Some(soname), Some(filename))
        }
        SharedRuntimeMode::SharedStd => (None, None),
    };

    let runtime_deps = RuntimeDeps {
        abi_hash,
        bundle_sha256,
        soname: std_soname,
        filename: std_filename,
        sdk_soname,
        sdk_filename,
        url: opts.runtime_url.clone(),
    };
    runtime_deps
        .validate()
        .map_err(|e| format!("invalid runtime_deps: {e}"))?;

    let wrapper_cfg = RustcWrapperConfig {
        mode,
        store_dir,
        sdk_meta_dir,
        manifest: loaded_meta,
        target_triple: Some(target_triple.as_str().to_owned()),
    };
    Ok((wrapper_cfg, runtime_deps))
}

fn compile_c_artifact(
    project_dir: &Path,
    target: ArtifactKind,
    target_triple: &TargetTriple,
) -> Result<PathBuf, String> {
    if target != ArtifactKind::Native {
        return Err(
            "Makefile-based C plugins currently support --target native (or pass --artifact <path>)"
                .to_owned(),
        );
    }
    let status = Command::new("make")
        .current_dir(project_dir)
        .status()
        .map_err(|e| format!("failed to invoke make in '{}': {e}", project_dir.display()))?;
    if !status.success() {
        return Err(format!("make failed with status {status}"));
    }
    let (_, ext) = native_lib_affixes(target_triple.as_str());
    let build_candidate = project_dir.join("build").join(format!("libplugin.{ext}"));
    let candidate = if probe_regular_file_nofollow(&build_candidate)? {
        build_candidate
    } else {
        project_dir.join(format!("libplugin.{ext}"))
    };
    if !probe_regular_file_nofollow(&candidate)? {
        return Err(format!(
            "compiled C artifact not found at '{}' (pass --artifact <path> if your Makefile outputs another name)",
            candidate.display()
        ));
    }
    Ok(candidate)
}

struct RustCompileRequest<'a> {
    project_dir: &'a Path,
    manifest: &'a PluginManifestFile,
    target: ArtifactKind,
    host_triple: &'a TargetTriple,
    target_triple: &'a TargetTriple,
    release: bool,
    wasm_cfg: &'a WasmBuildConfig,
    wrapper_cfg: Option<&'a RustcWrapperConfig>,
}

fn compile_rust_artifact(req: &RustCompileRequest<'_>) -> Result<PathBuf, String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(req.project_dir).arg("build");
    if req.release {
        cmd.arg("--release");
    }

    match req.target {
        ArtifactKind::Wasm => {
            cmd.args(["--target", req.target_triple.as_str()]);
            req.wasm_cfg.apply_to_cargo_command(&mut cmd, req.release)?;
        }
        ArtifactKind::Native => {
            // Pass `--target` for cross-compilation AND whenever RUSTC_WRAPPER
            // is active so Cargo tags target crates with `--target` while omitting it
            // for host build scripts, proc-macros, and their rlib dependencies.
            let used_target_flag =
                req.target_triple.as_str() != req.host_triple.as_str() || req.wrapper_cfg.is_some();
            if used_target_flag {
                cmd.args(["--target", req.target_triple.as_str()]);
            }
            if let Some(wcfg) = req.wrapper_cfg {
                let sdk_feature = match wcfg.mode {
                    SharedRuntimeMode::SharedRuntime => "cordis-plugin-sdk/shared-runtime",
                    SharedRuntimeMode::SharedStd => "cordis-plugin-sdk/shared-std",
                };
                cmd.args(["--features", sdk_feature]);
                let exe = std::env::current_exe()
                    .map_err(|e| format!("failed to locate current cordis executable: {e}"))?;
                let mut tmp = tempfile::NamedTempFile::new()
                    .map_err(|e| format!("failed to create rustc-wrapper config file: {e}"))?;
                let json = serde_json::to_string(wcfg)
                    .map_err(|e| format!("failed to serialize rustc-wrapper config: {e}"))?;
                tmp.write_all(json.as_bytes())
                    .map_err(|e| format!("failed to write rustc-wrapper config: {e}"))?;
                let cfg_path = tmp.into_temp_path();
                cmd.env("RUSTC_WRAPPER", &exe)
                    .env(ENV_RUSTC_WRAPPER_ACTIVE, "1")
                    .env(ENV_RUSTC_WRAPPER_CONFIG, cfg_path.as_os_str());
                let status = cmd
                    .status()
                    .map_err(|e| format!("failed to invoke cargo build: {e}"))?;
                drop(cfg_path);
                if !status.success() {
                    return Err(format!("cargo build failed with status {status}"));
                }
                return locate_built_artifact(
                    req.project_dir,
                    req.manifest,
                    req.target,
                    req.target_triple,
                    req.release,
                    true,
                );
            }
        }
    }

    let status = cmd
        .status()
        .map_err(|e| format!("failed to invoke cargo build: {e}"))?;
    if !status.success() {
        return Err(format!("cargo build failed with status {status}"));
    }
    let used_target_flag = match req.target {
        ArtifactKind::Wasm => true,
        ArtifactKind::Native => {
            req.target_triple.as_str() != req.host_triple.as_str() || req.wrapper_cfg.is_some()
        }
    };
    locate_built_artifact(
        req.project_dir,
        req.manifest,
        req.target,
        req.target_triple,
        req.release,
        used_target_flag,
    )
}

fn locate_built_artifact(
    project_dir: &Path,
    manifest: &PluginManifestFile,
    target: ArtifactKind,
    target_triple: &TargetTriple,
    release: bool,
    used_target_flag: bool,
) -> Result<PathBuf, String> {
    let profile_dir = if release { "release" } else { "debug" };
    let (_, stem) = crate::cmd::derive_rust_pkg_and_crate_name(&manifest.plugin_id);
    let candidate = match target {
        ArtifactKind::Wasm => project_dir
            .join("target")
            .join(target_triple.as_str())
            .join(profile_dir)
            .join(format!("{stem}.wasm")),
        ArtifactKind::Native => {
            let (prefix, ext) = native_lib_affixes(target_triple.as_str());
            let filename = format!("{prefix}{stem}.{ext}");
            let target_path = project_dir
                .join("target")
                .join(target_triple.as_str())
                .join(profile_dir)
                .join(&filename);
            if used_target_flag {
                target_path
            } else {
                let host_path = project_dir.join("target").join(profile_dir).join(&filename);
                if probe_regular_file_nofollow(&host_path)? {
                    host_path
                } else {
                    target_path
                }
            }
        }
    };
    if !probe_regular_file_nofollow(&candidate)? {
        return Err(format!(
            "compiled artifact not found at '{}' (use --artifact <path> if your [lib] name differs)",
            candidate.display()
        ));
    }
    Ok(candidate)
}

fn native_lib_affixes(triple: &str) -> (&'static str, &'static str) {
    if triple.contains("windows") {
        ("", "dll")
    } else if triple.contains("apple-darwin") {
        ("lib", "dylib")
    } else {
        ("lib", "so")
    }
}

fn write_atomic(dest: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    safe_fs::write_file_atomic(dest, bytes, mode)
        .map_err(|e| format!("failed to atomically replace '{}': {e}", dest.display()))
}
