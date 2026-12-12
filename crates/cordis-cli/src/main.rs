//! Developer CLI for scaffolding, validating, and auditing Cordis polyglot plugins.

mod bundle;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use bundle::{
    BUNDLE_SCHEMA_VERSION, BundleArtifact, BundleManifest, DEFAULT_HOST_COMPAT, sha256_bytes,
    validate_host_compat_expr, validate_safe_relative_entry,
};
use cordis_permissions::{PermissionLockEntry, PermissionLockfile};
use cordis_plugin_abi::v1::{
    PERMISSIONS_SCHEMA_VERSION, PermissionEntitlements, sanitize_localized_display,
    validate_plugin_id,
};
use serde::{Deserialize, Serialize};

const USAGE_NEW: &str = "usage: cordis new <plugin-id> [--template <rust|c>] [--out <dir>]";
const USAGE_BUILD: &str = "usage: cordis build --target <wasm|native> [--manifest <dir|file>] [--out <dir>] [--release] [--artifact <file>] [--abi <abi>] [--host-compat <semver-req>]";
const USAGE_PLUGIN_INSPECT: &str =
    "usage: cordis plugin inspect <manifest-or-bundle.json> [--locale <bcp47>]";
const USAGE_PERMS_DIFF: &str =
    "usage: cordis perms diff <lock.json> <manifest-or-bundle.json> [--locale <bcp47>]";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PluginManifestFile {
    plugin_id: String,
    #[serde(default = "default_version")]
    version: String,
    #[serde(default)]
    locales: Option<String>,
    #[serde(default)]
    permissions: PermissionEntitlements,
}

fn default_version() -> String {
    "0.1.0".to_owned()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::from(1)
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode, String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return Ok(ExitCode::SUCCESS);
    }

    match args[0].as_str() {
        "new" => cmd_new(&args[1..]),
        "build" => cmd_build(&args[1..]),
        "plugin" => match args.get(1).map(String::as_str) {
            Some("-h" | "--help" | "help") => {
                println!("{USAGE_PLUGIN_INSPECT}");
                Ok(ExitCode::SUCCESS)
            }
            Some("inspect") => cmd_plugin_inspect(&args[2..]),
            _ => Err(USAGE_PLUGIN_INSPECT.to_owned()),
        },
        "perms" => match args.get(1).map(String::as_str) {
            Some("-h" | "--help" | "help") => {
                println!("{USAGE_PERMS_DIFF}");
                Ok(ExitCode::SUCCESS)
            }
            Some("diff") => cmd_perms_diff(&args[2..]),
            _ => Err(USAGE_PERMS_DIFF.to_owned()),
        },
        other => Err(format!(
            "unknown subcommand '{other}'. Run `cordis --help` for usage."
        )),
    }
}

fn print_usage() {
    println!(
        "\
cordis — Cordis Polyglot Plugin CLI

USAGE:
    cordis new <plugin-id> [--template <rust|c>] [--out <dir>]
    cordis build --target <wasm|native> [--manifest <dir|file>] [--out <dir>] [--release] [--artifact <file>] [--abi <abi>] [--host-compat <semver-req>]
    cordis plugin inspect <manifest-or-bundle.json> [--locale <bcp47>]
    cordis perms diff <lock.json> <manifest-or-bundle.json> [--locale <bcp47>]"
    );
}

fn split_long_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--")
        && let Some((name, val)) = arg.split_once('=')
    {
        return (name, Some(val));
    }
    (arg, None)
}

fn take_opt_value(
    args: &[String],
    i: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, String> {
    let val = match inline {
        Some(v) => v,
        None => {
            *i += 1;
            args.get(*i)
                .map(String::as_str)
                .ok_or_else(|| format!("missing value for {flag}"))?
        }
    };
    if val.is_empty() || val.starts_with('-') {
        return Err(format!("missing or invalid value '{val}' for {flag}"));
    }
    Ok(val.to_owned())
}

fn cmd_new(args: &[String]) -> Result<ExitCode, String> {
    let mut plugin_id: Option<String> = None;
    let mut template = "rust".to_owned();
    let mut out_parent: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => {
                println!("{USAGE_NEW}");
                return Ok(ExitCode::SUCCESS);
            }
            "--template" | "-t" => {
                template = take_opt_value(args, &mut i, inline, "--template")?;
            }
            "--out" | "-o" => {
                out_parent = Some(PathBuf::from(take_opt_value(args, &mut i, inline, "--out")?));
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{}'", args[i]));
            }
            other => {
                if plugin_id.is_some() {
                    return Err(format!("unexpected extra argument '{other}'"));
                }
                plugin_id = Some(other.to_owned());
            }
        }
        i += 1;
    }

    let Some(plugin_id) = plugin_id else {
        return Err(USAGE_NEW.to_owned());
    };
    validate_plugin_id(&plugin_id)
        .map_err(|e| format!("invalid plugin_id '{plugin_id}': {e}"))?;

    if !matches!(template.as_str(), "rust" | "c") {
        return Err(format!(
            "unsupported template '{template}' (expected 'rust' or 'c'; JS/TS plugins use official Cordis tooling)"
        ));
    }

    let base_dir = match out_parent {
        Some(dir) => dir.join(&plugin_id),
        None => std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(&plugin_id),
    };
    if let Some(parent) = base_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create parent directory '{}': {e}",
                parent.display()
            )
        })?;
    }
    match fs::create_dir(&base_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "target directory '{}' already exists",
                base_dir.display()
            ));
        }
        Err(e) => {
            return Err(format!(
                "failed to create target directory '{}': {e}",
                base_dir.display()
            ));
        }
    }

    fs::create_dir_all(base_dir.join("src")).map_err(|e| e.to_string())?;
    fs::create_dir_all(base_dir.join("locales")).map_err(|e| e.to_string())?;

    let defines =
        if cordis_plugin_abi::v1::validate_permission_id(&format!("{plugin_id}:read")).is_ok() {
            serde_json::json!([
                {
                    "name": "read",
                    "level": "normal",
                    "description": "$permissions.define.read"
                }
            ])
        } else {
            serde_json::json!([])
        };

    let manifest_json = serde_json::json!({
        "plugin_id": plugin_id,
        "version": "0.1.0",
        "locales": "locales",
        "permissions": {
            "schema_version": PERMISSIONS_SCHEMA_VERSION,
            "defines": defines,
            "required": [
                {
                    "domain": "fs.read",
                    "targets": ["data"],
                    "reason": "$permissions.fs.read",
                    "allow_private_ips": false
                }
            ],
            "optional": []
        }
    });

    write_file(
        &base_dir.join("cordis.plugin.json"),
        &serde_json::to_string_pretty(&manifest_json).map_err(|e| e.to_string())?,
    )?;
    write_file(
        &base_dir.join("locales/en.json"),
        &serde_json::to_string_pretty(&serde_json::json!({
            "permissions.fs.read": "Read plugin configuration and state files from its data container.",
            "permissions.define.read": format!("Read data managed by {plugin_id}")
        }))
        .map_err(|e| e.to_string())?,
    )?;
    write_file(
        &base_dir.join("locales/zh-CN.json"),
        &serde_json::to_string_pretty(&serde_json::json!({
            "permissions.fs.read": "从插件数据容器中读取配置与状态文件。",
            "permissions.define.read": format!("读取 {plugin_id} 管理的数据")
        }))
        .map_err(|e| e.to_string())?,
    )?;

    match template.as_str() {
        "rust" => scaffold_rust(&base_dir, &plugin_id)?,
        "c" => scaffold_c(&base_dir, &plugin_id)?,
        _ => unreachable!(),
    }

    println!(
        "Scaffolded Cordis plugin '{}' (template: {}) at {}",
        plugin_id,
        template,
        base_dir.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn scaffold_rust(dir: &Path, plugin_id: &str) -> Result<(), String> {
    let raw_crate_name = plugin_id.replace('.', "-");
    let crate_name = if raw_crate_name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("cordis-{raw_crate_name}")
    } else {
        raw_crate_name
    };
    write_file(
        &dir.join("Cargo.toml"),
        &format!(
            r#"[package]
name = "{crate_name}"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["rlib", "cdylib"]

[features]
default = []
# Build as a Wasm Component (`cargo build --target wasm32-wasip2 --features wasm`)
wasm = ["cordis-plugin-sdk/wasm-component"]
# Build as a cross-rustc native dynamic library (`cargo build --features native`)
native = ["cordis-plugin-sdk/cdylib-export"]

[dependencies]
cordis-plugin-sdk = "0.6"
serde = {{ version = "1", features = ["derive"] }}
"#
        ),
    )?;
    write_file(
        &dir.join("src/lib.rs"),
        &format!(
            r#"use cordis_plugin_sdk::{{Context, PluginConfig, PluginResult, cordis_plugin}};
use serde::{{Deserialize, Serialize}};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PluginConfig)]
pub struct Config {{
    pub greeting: String,
}}

#[cordis_plugin(
    name = "{plugin_id}",
    permissions = ["fs:read"],
    locales = "locales",
)]
pub async fn apply(ctx: Context, config: Config) -> PluginResult<()> {{
    let data_dir = ctx.data_dir();
    ctx.on_dispose_sync(move || {{
        let _ = &data_dir;
    }})?;
    let _ = config.greeting;
    Ok(())
}}
"#
        ),
    )?;
    Ok(())
}

const CORDIS_ABI_H: &str = include_str!("../../cordis-plugin-abi/include/cordis_abi.h");

fn scaffold_c(dir: &Path, plugin_id: &str) -> Result<(), String> {
    fs::create_dir_all(dir.join("include")).map_err(|e| e.to_string())?;
    write_file(&dir.join("include/cordis_abi.h"), CORDIS_ABI_H)?;
    write_file(
        &dir.join("Makefile"),
        r#"CC ?= cc
CPPFLAGS ?= -Iinclude
CFLAGS ?= -std=c11 -Wall -Wextra -Werror -fPIC -O2
LDFLAGS ?= -shared

all: build/libplugin.so

build/libplugin.so: src/plugin.c include/cordis_abi.h
	mkdir -p build
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -o $@ src/plugin.c

clean:
	rm -rf build
"#,
    )?;

    let c_defines =
        if cordis_plugin_abi::v1::validate_permission_id(&format!("{plugin_id}:read")).is_ok() {
            serde_json::json!([
                {
                    "name": "read",
                    "level": "normal",
                    "description": format!("Read data managed by {plugin_id}")
                }
            ])
        } else {
            serde_json::json!([])
        };
    let c_perms_json = serde_json::json!({
        "schema_version": PERMISSIONS_SCHEMA_VERSION,
        "defines": c_defines,
        "required": [
            {
                "domain": "fs.read",
                "targets": ["data"],
                "reason": "Read plugin configuration and state files from its data container.",
                "allow_private_ips": false
            }
        ],
        "optional": []
    });
    let c_perms_escaped = serde_json::to_string(&c_perms_json)
        .map_err(|e| e.to_string())?
        .replace('\\', "\\\\")
        .replace('"', "\\\"");

    write_file(
        &dir.join("src/plugin.c"),
        &format!(
            r#"#include <stdlib.h>
#include <stdint.h>
#include "cordis_abi.h"

CORDIS_PLUGIN_DEFINE(
    "{plugin_id}",
    "0.1.0",
    CORDIS_CAP_RPC | CORDIS_CAP_PERMISSIONS,
    0u,
    NULL,
    0u,
    NULL,
    0u,
    "{c_perms_escaped}"
)

CORDIS_EXPORT void* cordis_alloc(size_t size) {{
    return malloc(size == 0 ? 1 : size);
}}

CORDIS_EXPORT void cordis_free(void* ptr, size_t size) {{
    (void)size;
    free(ptr);
}}

CORDIS_EXPORT int32_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* config_ptr,
    size_t config_len
) {{
    (void)host_ctx;
    (void)config_ptr;
    (void)config_len;
    return 0;
}}

CORDIS_EXPORT cordis_status_t cordis_plugin_apply(
    cordis_ctx_t* ctx,
    cordis_bytes_view_t config_json,
    cordis_bytes_owned_t* out_err
) {{
    (void)ctx;
    (void)config_json;
    (void)out_err;
    return CORDIS_OK;
}}
"#
        ),
    )?;
    Ok(())
}

fn validate_abi_for_target(target: &str, abi: &str) -> Result<(), String> {
    let valid = match target {
        "wasm" => matches!(abi, "wasm-component-v1" | "core-wasm-v1"),
        "native" => matches!(abi, "stabby-v1" | "c-abi-v1"),
        _ => false,
    };
    if !valid {
        return Err(format!("unsupported --abi '{abi}' for target '{target}'"));
    }
    Ok(())
}

fn cmd_build(args: &[String]) -> Result<ExitCode, String> {
    let mut target: Option<String> = None;
    let mut manifest_arg = PathBuf::from(".");
    let mut out_dir: Option<PathBuf> = None;
    let mut artifact_override: Option<PathBuf> = None;
    let mut abi_override: Option<String> = None;
    let mut host_compat: Option<String> = None;
    let mut release = false;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => {
                println!("{USAGE_BUILD}");
                return Ok(ExitCode::SUCCESS);
            }
            "--target" | "-t" => {
                target = Some(take_opt_value(args, &mut i, inline, "--target")?);
            }
            "--manifest" | "-m" => {
                manifest_arg = PathBuf::from(take_opt_value(args, &mut i, inline, "--manifest")?);
            }
            "--out" | "-o" => {
                out_dir = Some(PathBuf::from(take_opt_value(args, &mut i, inline, "--out")?));
            }
            "--artifact" => {
                artifact_override =
                    Some(PathBuf::from(take_opt_value(args, &mut i, inline, "--artifact")?));
            }
            "--abi" => {
                abi_override = Some(take_opt_value(args, &mut i, inline, "--abi")?);
            }
            "--host-compat" => {
                host_compat = Some(take_opt_value(args, &mut i, inline, "--host-compat")?);
            }
            "--release" => {
                if inline.is_some() {
                    return Err("option '--release' does not take a value".to_owned());
                }
                release = true;
            }
            _ => return Err(format!("unknown option '{}'", args[i])),
        }
        i += 1;
    }

    let target = target.ok_or_else(|| USAGE_BUILD.to_owned())?;
    if !matches!(target.as_str(), "wasm" | "native") {
        return Err(format!(
            "unsupported build target '{target}' (expected 'wasm' or 'native')"
        ));
    }
    if let Some(ref custom_abi) = abi_override {
        validate_abi_for_target(&target, custom_abi)?;
    }
    if let Some(ref hc) = host_compat {
        validate_host_compat_expr(hc)?;
    }

    let (plugin_dir, manifest_path) = if manifest_arg.is_dir() {
        (manifest_arg.clone(), manifest_arg.join("cordis.plugin.json"))
    } else {
        let dir = match manifest_arg.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        (dir, manifest_arg.clone())
    };
    let manifest = load_manifest(&manifest_path)?;
    validate_plugin_manifest(&manifest)?;

    let bundle_dir = out_dir.unwrap_or_else(|| plugin_dir.join("dist"));
    fs::create_dir_all(&bundle_dir).map_err(|e| e.to_string())?;
    let canon_bundle_dir = fs::canonicalize(&bundle_dir).map_err(|e| {
        format!(
            "failed to canonicalize bundle dir '{}': {e}",
            bundle_dir.display()
        )
    })?;

    let (built_artifact_path, abi, triple, required_caps) = if let Some(path) = artifact_override {
        let (default_abi, triple, default_caps) = match target.as_str() {
            "wasm" => (
                "wasm-component-v1",
                "wasm32-wasip2".to_owned(),
                vec!["cordis:plugin/host@0.1.0".to_owned()],
            ),
            "native" => (
                "stabby-v1",
                current_host_triple(),
                vec!["cordis.abi.v1".to_owned()],
            ),
            _ => unreachable!(),
        };
        let abi = abi_override.unwrap_or_else(|| default_abi.to_owned());
        let caps = if abi == "core-wasm-v1" {
            vec!["cordis.abi.v1".to_owned()]
        } else {
            default_caps
        };
        (path, abi, triple, caps)
    } else if plugin_dir.join("Cargo.toml").exists() {
        let expected_abi = match target.as_str() {
            "wasm" => "wasm-component-v1",
            "native" => "stabby-v1",
            _ => unreachable!(),
        };
        if let Some(ref custom) = abi_override
            && custom != expected_abi
        {
            return Err(format!(
                "--abi '{custom}' is incompatible with Rust cargo build for target '{target}' (expected '{expected_abi}'; pass --artifact for prebuilt binaries)"
            ));
        }
        build_rust_plugin(&plugin_dir, &target, release)?
    } else if plugin_dir.join("Makefile").exists() && target == "native" {
        if let Some(ref custom) = abi_override
            && custom != "c-abi-v1"
        {
            return Err(format!(
                "--abi '{custom}' is incompatible with C Makefile build for target 'native' (expected 'c-abi-v1')"
            ));
        }
        build_c_plugin(&plugin_dir)?
    } else {
        return Err(format!(
            "no supported project file (Cargo.toml / Makefile) found in '{}' for target '{target}' (or pass --artifact <file>)",
            plugin_dir.display()
        ));
    };

    let file_name = built_artifact_path
        .file_name()
        .ok_or_else(|| "built artifact has no filename".to_owned())?
        .to_string_lossy()
        .to_string();
    let rel_entry = format!("artifacts/{target}/{file_name}");

    // Read the artifact bytes once to eliminate TOCTOU between hashing and staging.
    let artifact_bytes = fs::read(&built_artifact_path).map_err(|e| {
        format!(
            "failed to read artifact '{}': {e}",
            built_artifact_path.display()
        )
    })?;
    let digest = sha256_bytes(&artifact_bytes);

    let bundle_path = canon_bundle_dir.join("cordis.bundle.json");
    let mut bundle = if bundle_path.exists() {
        let raw = fs::read_to_string(&bundle_path)
            .map_err(|e| format!("failed to read existing bundle: {e}"))?;
        let mut existing: BundleManifest = serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse existing bundle: {e}"))?;
        if existing.plugin_id != manifest.plugin_id {
            return Err(format!(
                "refusing to merge artifact for '{}' into existing bundle for '{}'",
                manifest.plugin_id, existing.plugin_id
            ));
        }
        existing.version = manifest.version.clone();
        if let Some(hc) = host_compat {
            existing.host_compat = hc;
        }
        existing.locales = manifest.locales.clone();
        existing.permissions = manifest.permissions.clone();
        existing
    } else {
        BundleManifest {
            bundle_schema: BUNDLE_SCHEMA_VERSION,
            plugin_id: manifest.plugin_id.clone(),
            version: manifest.version.clone(),
            host_compat: host_compat.unwrap_or_else(|| DEFAULT_HOST_COMPAT.to_owned()),
            locales: manifest.locales.clone(),
            permissions: manifest.permissions.clone(),
            artifacts: Vec::new(),
            extensions: BTreeMap::new(),
        }
    };

    bundle.upsert_artifact(BundleArtifact {
        target: target.clone(),
        abi,
        triple,
        entry: rel_entry.clone(),
        artifact_digest: digest.clone(),
        required_caps,
    });
    bundle.validate()?;

    let dest_parent = canon_bundle_dir.join("artifacts").join(&target);
    fs::create_dir_all(&dest_parent).map_err(|e| e.to_string())?;
    let canon_dest_parent = fs::canonicalize(&dest_parent).map_err(|e| {
        format!(
            "failed to canonicalize artifact dir '{}': {e}",
            dest_parent.display()
        )
    })?;
    if !canon_dest_parent.starts_with(&canon_bundle_dir) || canon_dest_parent == canon_bundle_dir {
        return Err(format!(
            "artifact destination '{}' escapes bundle directory '{}'",
            dest_parent.display(),
            canon_bundle_dir.display()
        ));
    }
    let dest_path = canon_dest_parent.join(&file_name);
    if let Ok(meta) = fs::symlink_metadata(&dest_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to overwrite symlink artifact '{}'",
            dest_path.display()
        ));
    }
    let canon_built = fs::canonicalize(&built_artifact_path).map_err(|e| {
        format!(
            "failed to canonicalize artifact '{}': {e}",
            built_artifact_path.display()
        )
    })?;
    let same_dest = match fs::canonicalize(&dest_path) {
        Ok(canon_dest) => canon_dest == canon_built,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(format!(
                "failed to inspect destination artifact '{}': {e}",
                dest_path.display()
            ));
        }
    };
    if !same_dest {
        use std::io::Write as _;
        let mut tmp = tempfile::NamedTempFile::new_in(&canon_dest_parent).map_err(|e| {
            format!(
                "failed to create staged artifact in '{}': {e}",
                canon_dest_parent.display()
            )
        })?;
        tmp.write_all(&artifact_bytes).map_err(|e| {
            format!(
                "failed to write staged artifact '{}': {e}",
                dest_path.display()
            )
        })?;
        tmp.persist(&dest_path).map_err(|e| {
            format!("failed to persist artifact '{}': {e}", dest_path.display())
        })?;
    }

    if let Some(rel_locales) = manifest.locales.as_deref() {
        validate_safe_relative_entry(rel_locales)
            .map_err(|e| format!("invalid locales path '{rel_locales}' in plugin manifest: {e}"))?;
        let rel_path = Path::new(rel_locales);
        let canon_plugin = fs::canonicalize(&plugin_dir)
            .map_err(|e| format!("failed to canonicalize plugin dir: {e}"))?;
        let src_locales = canon_plugin.join(rel_path);
        if src_locales.exists() {
            let canon_src = fs::canonicalize(&src_locales)
                .map_err(|e| format!("failed to canonicalize locales dir: {e}"))?;
            if !canon_src.starts_with(&canon_plugin) {
                return Err(format!(
                    "locales directory '{}' escapes plugin directory",
                    src_locales.display()
                ));
            }
            if canon_src.is_dir() {
                let dst_locales = canon_bundle_dir.join(rel_path);
                fs::create_dir_all(&dst_locales).map_err(|e| {
                    format!(
                        "failed to create bundle locales dir '{}': {e}",
                        dst_locales.display()
                    )
                })?;
                let canon_dst_locales = fs::canonicalize(&dst_locales).map_err(|e| {
                    format!(
                        "failed to canonicalize bundle locales dir '{}': {e}",
                        dst_locales.display()
                    )
                })?;
                if !canon_dst_locales.starts_with(&canon_bundle_dir)
                    || canon_dst_locales == canon_bundle_dir
                {
                    return Err(format!(
                        "bundle locales directory '{}' escapes bundle directory '{}'",
                        dst_locales.display(),
                        canon_bundle_dir.display()
                    ));
                }
                if canon_dst_locales != canon_src {
                    let entries = fs::read_dir(&canon_src).map_err(|e| {
                        format!(
                            "failed to read locales dir '{}': {e}",
                            canon_src.display()
                        )
                    })?;
                    for entry in entries {
                        let entry = entry.map_err(|e| {
                            format!(
                                "failed to read entry in locales dir '{}': {e}",
                                canon_src.display()
                            )
                        })?;
                        let path = entry.path();
                        if path.extension().and_then(|s| s.to_str()) != Some("json") {
                            continue;
                        }
                        let canon_entry = fs::canonicalize(&path).map_err(|e| {
                            format!(
                                "failed to canonicalize locale file '{}': {e}",
                                path.display()
                            )
                        })?;
                        if !canon_entry.starts_with(&canon_src) || !canon_entry.is_file() {
                            return Err(format!(
                                "locale file '{}' escapes locales directory",
                                path.display()
                            ));
                        }
                        let Some(name) = path.file_name() else {
                            continue;
                        };
                        let dst_file = canon_dst_locales.join(name);
                        if let Ok(meta) = fs::symlink_metadata(&dst_file)
                            && meta.file_type().is_symlink()
                        {
                            return Err(format!(
                                "refusing to overwrite symlink locale file '{}'",
                                dst_file.display()
                            ));
                        }
                        let same_file = match fs::canonicalize(&dst_file) {
                            Ok(canon_dst) => canon_dst == canon_entry,
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                            Err(e) => {
                                return Err(format!(
                                    "failed to inspect destination locale file '{}': {e}",
                                    dst_file.display()
                                ));
                            }
                        };
                        if !same_file {
                            use std::io::Write as _;
                            let bytes = fs::read(&canon_entry).map_err(|e| {
                                format!("failed to read locale file '{}': {e}", path.display())
                            })?;
                            let mut tmp =
                                tempfile::NamedTempFile::new_in(&canon_dst_locales).map_err(
                                    |e| {
                                        format!(
                                            "failed to create temp locale file in '{}': {e}",
                                            canon_dst_locales.display()
                                        )
                                    },
                                )?;
                            tmp.write_all(&bytes).map_err(|e| {
                                format!(
                                    "failed to write temp locale file '{}': {e}",
                                    dst_file.display()
                                )
                            })?;
                            tmp.persist(&dst_file).map_err(|e| {
                                format!(
                                    "failed to persist locale file '{}': {e}",
                                    dst_file.display()
                                )
                            })?;
                        }
                    }
                }
            }
        }
    }

    let bundle_json = serde_json::to_string_pretty(&bundle).map_err(|e| e.to_string())?;
    {
        use std::io::Write as _;
        let mut tmp = tempfile::NamedTempFile::new_in(&canon_bundle_dir).map_err(|e| {
            format!(
                "failed to create temp manifest in '{}': {e}",
                canon_bundle_dir.display()
            )
        })?;
        tmp.write_all(bundle_json.as_bytes())
            .map_err(|e| format!("failed to write temp manifest: {e}"))?;
        tmp.persist(&bundle_path).map_err(|e| {
            format!("failed to atomically replace '{}': {e}", bundle_path.display())
        })?;
    }

    println!(
        "Built {} artifact for '{}' -> {} ({})",
        target,
        sanitize_localized_display(&manifest.plugin_id),
        bundle_path.display(),
        digest
    );
    Ok(ExitCode::SUCCESS)
}

fn current_host_triple() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

fn build_rust_plugin(
    plugin_dir: &Path,
    target: &str,
    release: bool,
) -> Result<(PathBuf, String, String, Vec<String>), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(plugin_dir)
        .args(["build", "--message-format=json"]);
    if release {
        cmd.arg("--release");
    }
    let (abi, triple, caps, profile_dir) = match target {
        "wasm" => {
            cmd.args(["--target", "wasm32-wasip2", "--features", "wasm"]);
            let profile = if release { "release" } else { "debug" };
            (
                "wasm-component-v1".to_owned(),
                "wasm32-wasip2".to_owned(),
                vec!["cordis:plugin/host@0.1.0".to_owned()],
                plugin_dir.join("target").join("wasm32-wasip2").join(profile),
            )
        }
        "native" => {
            cmd.args(["--features", "native"]);
            let profile = if release { "release" } else { "debug" };
            (
                "stabby-v1".to_owned(),
                current_host_triple(),
                vec!["cordis.abi.v1".to_owned()],
                plugin_dir.join("target").join(profile),
            )
        }
        _ => unreachable!(),
    };

    let output = cmd
        .output()
        .map_err(|e| format!("failed to invoke cargo build: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo build --target {target} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let expected_manifest = fs::canonicalize(plugin_dir.join("Cargo.toml")).ok();
    let artifact = parse_cargo_json_artifact(&output.stdout, target, expected_manifest.as_deref())
        .or_else(|| find_built_artifact(&profile_dir, target).ok())
        .ok_or_else(|| {
            format!(
                "no built {target} artifact found in cargo build output or '{}'",
                profile_dir.display()
            )
        })?;
    Ok((artifact, abi, triple, caps))
}

fn parse_cargo_json_artifact(
    stdout: &[u8],
    target: &str,
    expected_manifest: Option<&Path>,
) -> Option<PathBuf> {
    let text = std::str::from_utf8(stdout).ok()?;
    let mut matched_path = None;
    for line in text.lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
            continue;
        }
        if let Some(expected) = expected_manifest {
            let Some(art_manifest) = val.get("manifest_path").and_then(|v| v.as_str()) else {
                continue;
            };
            if fs::canonicalize(art_manifest).ok().as_deref() != Some(expected) {
                continue;
            }
        }
        let kinds = val
            .get("target")
            .and_then(|t| t.get("kind"))
            .and_then(|k| k.as_array());
        if let Some(kinds) = kinds {
            let is_proc_macro = kinds.iter().any(|k| k.as_str() == Some("proc-macro"));
            let is_cdylib_or_bin = kinds
                .iter()
                .any(|k| matches!(k.as_str(), Some("cdylib") | Some("bin")));
            if is_proc_macro || !is_cdylib_or_bin {
                continue;
            }
        }
        let Some(filenames) = val.get("filenames").and_then(|v| v.as_array()) else {
            continue;
        };
        for f in filenames.iter().filter_map(|v| v.as_str()) {
            let p = PathBuf::from(f);
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
            let ok = match target {
                "wasm" => ext == "wasm",
                "native" => matches!(ext, "so" | "dylib" | "dll"),
                _ => false,
            };
            if ok && p.is_file() {
                matched_path = Some(p);
            }
        }
    }
    matched_path
}

fn build_c_plugin(plugin_dir: &Path) -> Result<(PathBuf, String, String, Vec<String>), String> {
    let output = Command::new("make")
        .current_dir(plugin_dir)
        .output()
        .map_err(|e| format!("failed to invoke make: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "make failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let artifact = plugin_dir.join("build/libplugin.so");
    if !artifact.exists() {
        return Err(format!(
            "expected C artifact '{}' was not produced",
            artifact.display()
        ));
    }
    Ok((
        artifact,
        "c-abi-v1".to_owned(),
        current_host_triple(),
        vec!["cordis.abi.v1".to_owned()],
    ))
}

fn find_built_artifact(profile_dir: &Path, target: &str) -> Result<PathBuf, String> {
    let entries = fs::read_dir(profile_dir)
        .map_err(|e| format!("failed to scan '{}': {e}", profile_dir.display()))?;
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let matched = match target {
            "wasm" => ext == "wasm",
            "native" => matches!(ext, "so" | "dylib" | "dll"),
            _ => false,
        };
        if matched {
            candidates.push(path);
        }
    }
    candidates.sort();
    candidates.into_iter().next().ok_or_else(|| {
        format!(
            "no built {target} artifact found in '{}'",
            profile_dir.display()
        )
    })
}

fn cmd_plugin_inspect(args: &[String]) -> Result<ExitCode, String> {
    let Some((manifest_path, locale)) = parse_single_path_and_locale(args, "plugin inspect")?
    else {
        println!("{USAGE_PLUGIN_INSPECT}");
        return Ok(ExitCode::SUCCESS);
    };
    let loaded = load_manifest_or_bundle(&manifest_path)?;
    let manifest = &loaded.manifest;

    let external_catalog = load_locale_catalog(&manifest_path, manifest.locales.as_deref(), &locale);

    println!("Plugin:   {}", sanitize_localized_display(&manifest.plugin_id));
    println!("Version:  {}", sanitize_localized_display(&manifest.version));
    println!("Locale:   {}", sanitize_localized_display(&locale));
    if let Some(bundle) = &loaded.bundle {
        println!(
            "Bundle:   schema v{} (host_compat: {})",
            bundle.bundle_schema,
            sanitize_localized_display(&bundle.host_compat)
        );
        if !bundle.artifacts.is_empty() {
            println!("\nBundle Artifacts ({}):", bundle.artifacts.len());
            for art in &bundle.artifacts {
                println!(
                    "  - {} [{} / {}] -> {} ({})",
                    sanitize_localized_display(&art.target),
                    sanitize_localized_display(&art.abi),
                    sanitize_localized_display(&art.triple),
                    sanitize_localized_display(&art.entry),
                    sanitize_localized_display(&art.artifact_digest),
                );
            }
        }
    }

    if !manifest.permissions.defines.is_empty() {
        println!("\nDefined Custom Permissions:");
        for def in &manifest.permissions.defines {
            let full_id = format!("{}:{}", manifest.plugin_id, def.name);
            let desc = resolve_with_catalog(&def.description, &locale, &external_catalog);
            println!(
                "  - {} ({:?}): {}",
                sanitize_localized_display(&full_id),
                def.level,
                sanitize_localized_display(&desc)
            );
        }
    }

    println!(
        "\nRequired Permissions ({}):",
        manifest.permissions.required.len()
    );
    for req in &manifest.permissions.required {
        let targets = if req.targets.is_empty() {
            "-".to_owned()
        } else {
            req.targets.join(", ")
        };
        let reason = resolve_with_catalog(&req.reason, &locale, &external_catalog);
        println!(
            "  - {} [{}] — {}",
            sanitize_localized_display(&req.domain),
            sanitize_localized_display(&targets),
            sanitize_localized_display(&reason)
        );
    }

    if !manifest.permissions.optional.is_empty() {
        println!(
            "\nOptional Permissions ({}):",
            manifest.permissions.optional.len()
        );
        for req in &manifest.permissions.optional {
            let targets = if req.targets.is_empty() {
                "-".to_owned()
            } else {
                req.targets.join(", ")
            };
            let reason = resolve_with_catalog(&req.reason, &locale, &external_catalog);
            println!(
                "  - {} [{}] — {}",
                sanitize_localized_display(&req.domain),
                sanitize_localized_display(&targets),
                sanitize_localized_display(&reason)
            );
        }
    }

    Ok(ExitCode::SUCCESS)
}

fn cmd_perms_diff(args: &[String]) -> Result<ExitCode, String> {
    let mut positional = Vec::new();
    let mut locale = "en".to_owned();
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => {
                println!("{USAGE_PERMS_DIFF}");
                return Ok(ExitCode::SUCCESS);
            }
            "--locale" | "-l" => {
                locale = take_opt_value(args, &mut i, inline, "--locale")?;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{}'", args[i]));
            }
            other => positional.push(other.to_owned()),
        }
        i += 1;
    }
    if positional.len() != 2 {
        return Err(USAGE_PERMS_DIFF.to_owned());
    }

    let lock_raw = fs::read_to_string(&positional[0])
        .map_err(|e| format!("failed to read lockfile '{}': {e}", positional[0]))?;
    let lockfile: PermissionLockfile = serde_json::from_str(&lock_raw)
        .map_err(|e| format!("failed to parse lockfile '{}': {e}", positional[0]))?;
    if lockfile.version != 1 {
        return Err(format!(
            "unsupported lockfile version {} in '{}' (expected version 1)",
            lockfile.version, positional[0]
        ));
    }

    let manifest_path = PathBuf::from(&positional[1]);
    let loaded = load_manifest_or_bundle(&manifest_path)?;
    let manifest = &loaded.manifest;
    let external_catalog = load_locale_catalog(&manifest_path, manifest.locales.as_deref(), &locale);

    let mut requested = lock_entry_from_manifest(manifest);
    if let Some(bundle) = &loaded.bundle {
        requested.artifact_digest = bundle.primary_digest();
    }
    let diff = lockfile.diff_upgrade(&manifest.plugin_id, &requested);

    println!(
        "Permission diff for '{}':",
        sanitize_localized_display(&manifest.plugin_id)
    );
    if !diff.added_permissions.is_empty() {
        println!(
            "  + permissions: {}",
            diff.added_permissions
                .iter()
                .map(|s| sanitize_localized_display(s))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for perm in &diff.added_permissions {
            let mut seen_reasons = BTreeSet::new();
            for req in manifest
                .permissions
                .required
                .iter()
                .chain(manifest.permissions.optional.iter())
                .filter(|req| cordis_permissions::normalize_permission_id(&req.domain) == *perm)
            {
                let reason = resolve_with_catalog(&req.reason, &locale, &external_catalog);
                if !reason.is_empty() && seen_reasons.insert(reason.clone()) {
                    println!(
                        "    - {}: {}",
                        sanitize_localized_display(perm),
                        sanitize_localized_display(&reason)
                    );
                }
            }
        }
    }
    if !diff.added_hosts.is_empty() {
        println!(
            "  + hosts:       {}",
            diff.added_hosts
                .iter()
                .map(|s| sanitize_localized_display(s))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !diff.added_env.is_empty() {
        println!(
            "  + env:         {}",
            diff.added_env
                .iter()
                .map(|s| sanitize_localized_display(s))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !diff.added_paths.is_empty() {
        println!(
            "  + paths:       {}",
            diff.added_paths
                .iter()
                .map(|s| sanitize_localized_display(s))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if diff.escalated_private_ips {
        println!("  + private_ips: true (escalated)");
    }

    if diff.requires_reapproval() {
        println!("Status: REAPPROVAL_REQUIRED (privilege escalation detected)");
        Ok(ExitCode::from(2))
    } else {
        println!("Status: OK (no new permissions requested)");
        Ok(ExitCode::SUCCESS)
    }
}

fn lock_entry_from_manifest(manifest: &PluginManifestFile) -> PermissionLockEntry {
    cordis_permissions::lock_entry_from_entitlements(
        &manifest.plugin_id,
        manifest.version.clone(),
        &manifest.permissions,
    )
}

fn parse_single_path_and_locale(
    args: &[String],
    cmd: &str,
) -> Result<Option<(PathBuf, String)>, String> {
    let mut path: Option<PathBuf> = None;
    let mut locale = "en".to_owned();
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => return Ok(None),
            "--locale" | "-l" => {
                locale = take_opt_value(args, &mut i, inline, "--locale")?;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{}'", args[i]));
            }
            other => {
                if path.is_some() {
                    return Err(format!("unexpected extra argument '{other}' for {cmd}"));
                }
                path = Some(PathBuf::from(other));
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| format!("missing manifest path for cordis {cmd}"))?;
    Ok(Some((path, locale)))
}

fn validate_plugin_manifest(manifest: &PluginManifestFile) -> Result<(), String> {
    if manifest.version.trim().is_empty() {
        return Err("manifest version must not be empty".to_owned());
    }
    validate_plugin_id(&manifest.plugin_id)
        .map_err(|e| format!("invalid plugin_id '{}': {e}", manifest.plugin_id))?;
    manifest
        .permissions
        .validate(&manifest.plugin_id)
        .map_err(|e| format!("invalid permissions manifest: {e}"))?;
    if let Some(ref locales) = manifest.locales {
        validate_safe_relative_entry(locales)
            .map_err(|e| format!("invalid locales path: {e}"))?;
    }
    Ok(())
}

struct LoadedInput {
    manifest: PluginManifestFile,
    bundle: Option<BundleManifest>,
}

fn load_manifest_or_bundle(path: &Path) -> Result<LoadedInput, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse JSON '{}': {e}", path.display()))?;

    if val.get("bundle_schema").is_some() {
        let bundle: BundleManifest = serde_json::from_value(val)
            .map_err(|e| format!("failed to parse bundle '{}': {e}", path.display()))?;
        bundle.validate()?;
        let manifest = PluginManifestFile {
            plugin_id: bundle.plugin_id.clone(),
            version: bundle.version.clone(),
            locales: bundle.locales.clone(),
            permissions: bundle.permissions.clone(),
        };
        Ok(LoadedInput {
            manifest,
            bundle: Some(bundle),
        })
    } else {
        let manifest: PluginManifestFile = serde_json::from_value(val)
            .map_err(|e| format!("failed to parse manifest '{}': {e}", path.display()))?;
        validate_plugin_manifest(&manifest)?;
        Ok(LoadedInput {
            manifest,
            bundle: None,
        })
    }
}

fn load_manifest(path: &Path) -> Result<PluginManifestFile, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read manifest '{}': {e}", path.display()))?;
    serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse manifest '{}': {e}", path.display()))
}

fn load_locale_catalog(
    manifest_path: &Path,
    locales_dir: Option<&str>,
    locale: &str,
) -> BTreeMap<String, String> {
    let Some(dir_name) = locales_dir else {
        return BTreeMap::new();
    };
    let parent = match manifest_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // Enforce strict relative locales_dir and BCP 47 locale token to prevent path traversal.
    if validate_safe_relative_entry(dir_name).is_err() {
        return BTreeMap::new();
    }
    if locale.is_empty()
        || !locale
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return BTreeMap::new();
    }
    let Ok(canon_parent) = fs::canonicalize(parent) else {
        return BTreeMap::new();
    };
    let Ok(canon_locales_dir) = fs::canonicalize(canon_parent.join(dir_name)) else {
        return BTreeMap::new();
    };
    if !canon_locales_dir.starts_with(&canon_parent) || !canon_locales_dir.is_dir() {
        return BTreeMap::new();
    }
    let candidate = canon_locales_dir.join(format!("{locale}.json"));
    let Ok(canon_candidate) = fs::canonicalize(&candidate) else {
        return BTreeMap::new();
    };
    if !canon_candidate.starts_with(&canon_locales_dir) || !canon_candidate.is_file() {
        return BTreeMap::new();
    }
    let Ok(raw) = fs::read_to_string(canon_candidate) else {
        return BTreeMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn resolve_with_catalog(
    text: &cordis_plugin_abi::v1::LocalizedText,
    locale: &str,
    catalog: &BTreeMap<String, String>,
) -> String {
    let resolved = text.resolve(locale);
    if let Some(key) = resolved.strip_prefix('$')
        && let Some(val) = catalog.get(key)
    {
        return val.clone();
    }
    resolved.to_owned()
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|e| format!("failed to write '{}': {e}", path.display()))
}
