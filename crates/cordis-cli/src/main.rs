//! Developer CLI for scaffolding, validating, and auditing Cordis polyglot plugins.

mod bundle;
mod wasm_config;
mod runtime;
mod tls_audit;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use bundle::{
    BUNDLE_SCHEMA_VERSION, BundleArtifact, BundleManifest, DEFAULT_HOST_COMPAT, sha256_bytes,
    validate_abi_for_target, validate_host_compat_expr, validate_safe_relative_entry,
    validate_semver_version,
};
use cordis_permissions::{PermissionLockEntry, PermissionLockfile};
use cordis_plugin_abi::v1::{
    PERMISSIONS_SCHEMA_VERSION, PermissionEntitlements, sanitize_localized_display,
    validate_plugin_id,
};
use serde::{Deserialize, Serialize};
use wasm_config::WasmBuildConfig;

const USAGE_NEW: &str = "usage: cordis new <plugin-id> [--template <rust|c>] [--out <dir>]";
const USAGE_BUILD: &str = "usage: cordis build --target <wasm|native> [--manifest <dir|file>] [--out <dir>] [--release] [--artifact <file>] [--abi <abi>] [--host-compat <semver-req>] [--shared-runtime|--shared-std] [--runtime-store <dir>] [--abi-hash <16-hex>] [--bundle-sha256 <64-hex>] [--std-soname <name>] [--sdk-soname <name>] [--runtime-url <url>]";
const USAGE_RUNTIME: &str = "usage: cordis runtime <gc|fetch> --store <dir> [--keep <hash>]... [--manifest <cordis.bundle.json>]...";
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
    if std::env::var(runtime::ENV_RUSTC_WRAPPER_ACTIVE).as_deref() == Ok("1") {
        return match runtime::run_rustc_wrapper(&args) {
            Ok(code) => code,
            Err(msg) => {
                eprintln!("error: {msg}");
                ExitCode::from(1)
            }
        };
    }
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
        "rustc-wrapper" => runtime::run_rustc_wrapper(&args[1..]),
        "runtime" => cmd_runtime(&args[1..]),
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
    cordis perms diff <lock.json> <manifest-or-bundle.json> [--locale <bcp47>]
    cordis runtime <gc|fetch> --store <dir> [--keep <hash>]... [--manifest <cordis.bundle.json>]...
    cordis rustc-wrapper <rustc> [args...]"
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
    match inline {
        Some(v) => {
            if v.is_empty() {
                return Err(format!("missing value for {flag}"));
            }
            Ok(v.to_owned())
        }
        None => {
            *i += 1;
            let val = args
                .get(*i)
                .map(String::as_str)
                .ok_or_else(|| format!("missing value for {flag}"))?;
            if val.is_empty() || val.starts_with('-') {
                return Err(format!("missing or invalid value '{val}' for {flag}"));
            }
            Ok(val.to_owned())
        }
    }
}

fn cmd_new(args: &[String]) -> Result<ExitCode, String> {
    let mut plugin_id: Option<String> = None;
    let mut template = "rust".to_owned();
    let mut out_parent: Option<PathBuf> = None;
    let mut end_of_opts = false;
    let mut i = 0;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if end_of_opts {
            if plugin_id.is_some() {
                return Err(format!("unexpected extra argument '{}'", args[i]));
            }
            plugin_id = Some(args[i].clone());
            i += 1;
            continue;
        }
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

    let init_result: Result<(), String> = (|| {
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
        Ok(())
    })();

    if let Err(err) = init_result {
        let _ = fs::remove_dir_all(&base_dir);
        return Err(err);
    }

    println!(
        "Scaffolded Cordis plugin '{}' (template: {}) at {}",
        plugin_id,
        template,
        base_dir.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn is_rust_keyword(name: &str) -> bool {
    matches!(
        name,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "gen"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "macro"
            | "override"
            | "priv"
            | "try"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
    )
}

fn scaffold_rust(dir: &Path, plugin_id: &str) -> Result<(), String> {
    let raw_crate_name = plugin_id.replace('.', "-");
    let crate_name = if raw_crate_name.starts_with(|c: char| c.is_ascii_digit())
        || is_rust_keyword(&raw_crate_name)
    {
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
CFLAGS ?= -std=c11 -Wall -Wextra -Werror -O2

ifeq ($(OS),Windows_NT)
EXT := dll
SHLIB_CFLAGS :=
SHLIB_LDFLAGS := -shared
ifeq ($(findstring sh,$(notdir $(SHELL))),)
MKDIR_BUILD = if not exist build mkdir build
RM_BUILD = if exist build rmdir /s /q build
else
MKDIR_BUILD = mkdir -p build
RM_BUILD = rm -rf build
endif
else
UNAME_S := $(shell uname -s 2>/dev/null || echo Unknown)
ifeq ($(UNAME_S),Darwin)
EXT := dylib
SHLIB_CFLAGS := -fPIC
SHLIB_LDFLAGS := -dynamiclib
else ifneq (,$(findstring MINGW,$(UNAME_S))$(findstring MSYS,$(UNAME_S))$(findstring CYGWIN,$(UNAME_S))$(findstring Windows,$(UNAME_S)))
EXT := dll
SHLIB_CFLAGS :=
SHLIB_LDFLAGS := -shared
else
EXT := so
SHLIB_CFLAGS := -fPIC
SHLIB_LDFLAGS := -shared
endif
MKDIR_BUILD = mkdir -p build
RM_BUILD = rm -rf build
endif

TARGET := build/libplugin.$(EXT)

.PHONY: all clean

all: $(TARGET)

$(TARGET): src/plugin.c include/cordis_abi.h
	$(MKDIR_BUILD)
	$(CC) -Iinclude $(CPPFLAGS) $(SHLIB_CFLAGS) $(CFLAGS) $(SHLIB_LDFLAGS) $(LDFLAGS) -o $@ src/plugin.c

clean:
	$(RM_BUILD)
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

CORDIS_EXPORT const cordis_abi_header_t* cordis_plugin_describe(void);
CORDIS_EXPORT void* cordis_alloc(size_t size);
CORDIS_EXPORT void cordis_free(void* ptr, size_t size);
CORDIS_EXPORT int32_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* config_ptr,
    size_t config_len
);
CORDIS_EXPORT cordis_status_t cordis_plugin_apply(
    cordis_ctx_t* ctx,
    cordis_bytes_view_t config_json,
    cordis_bytes_owned_t* out_err
);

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

fn cmd_build(args: &[String]) -> Result<ExitCode, String> {
    let mut target: Option<String> = None;
    let mut manifest_arg = PathBuf::from(".");
    let mut out_dir: Option<PathBuf> = None;
    let mut artifact_override: Option<PathBuf> = None;
    let mut abi_override: Option<String> = None;
    let mut host_compat: Option<String> = None;
    let mut release = false;
    let mut wasm_cfg = WasmBuildConfig::default();
    let mut shared_std = false;
    let mut shared_runtime = false;
    let mut runtime_store: Option<PathBuf> = None;
    let mut abi_hash_opt: Option<String> = None;
    let mut bundle_sha256_opt: Option<String> = None;
    let mut std_soname_opt: Option<String> = None;
    let mut sdk_soname_opt: Option<String> = None;
    let mut runtime_url_opt: Option<String> = None;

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
            "--shared-std" => {
                if inline.is_some() {
                    return Err("option '--shared-std' does not take a value".to_owned());
                }
                shared_std = true;
            }
            "--shared-runtime" => {
                if inline.is_some() {
                    return Err("option '--shared-runtime' does not take a value".to_owned());
                }
                shared_runtime = true;
            }
            "--runtime-store" => {
                runtime_store = Some(PathBuf::from(take_opt_value(
                    args,
                    &mut i,
                    inline,
                    "--runtime-store",
                )?));
            }
            "--abi-hash" => {
                abi_hash_opt = Some(take_opt_value(args, &mut i, inline, "--abi-hash")?);
            }
            "--bundle-sha256" => {
                bundle_sha256_opt = Some(take_opt_value(args, &mut i, inline, "--bundle-sha256")?);
            }
            "--std-soname" => {
                std_soname_opt = Some(take_opt_value(args, &mut i, inline, "--std-soname")?);
            }
            "--sdk-soname" => {
                sdk_soname_opt = Some(take_opt_value(args, &mut i, inline, "--sdk-soname")?);
            }
            "--runtime-url" => {
                runtime_url_opt = Some(take_opt_value(args, &mut i, inline, "--runtime-url")?);
            }
            "--" if inline.is_none() => {
                if let Some(extra) = args.get(i + 1) {
                    return Err(format!("unexpected positional argument '{extra}'"));
                }
                break;
            }
            _ => {
                if !wasm_cfg.try_parse_flag(flag, inline, args, &mut i)? {
                    return Err(format!("unknown option '{}'", args[i]));
                }
            }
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
    if target == "wasm" {
        wasm_cfg.validate()?;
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
        let shared_mode = if shared_runtime {
            Some(runtime::SharedRuntimeMode::SharedRuntime)
        } else if shared_std {
            Some(runtime::SharedRuntimeMode::SharedStd)
        } else {
            None
        };
        build_rust_plugin(
            &plugin_dir,
            &target,
            release,
            &wasm_cfg,
            shared_mode,
            runtime_store.as_deref(),
        )?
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
    if target == "native" && (shared_std || shared_runtime) {
        bundle::audit_native_safe_unload_artifact(&artifact_bytes)?;
    }
    let digest = sha256_bytes(&artifact_bytes);

    let bundle_path = canon_bundle_dir.join("cordis.bundle.json");
    if let Ok(meta) = fs::symlink_metadata(&bundle_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to read or overwrite symlink bundle manifest '{}'",
            bundle_path.display()
        ));
    }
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

    let runtime_deps = if target == "native" && (shared_std || shared_runtime) {
        let abi_hash = abi_hash_opt.unwrap_or_else(|| {
            runtime::AbiHashInputs {
                rustc_version: env!("CARGO_PKG_VERSION").to_owned(),
                std_svh: "shared".to_owned(),
                target_triple: triple.clone(),
                panic_mode: "unwind".to_owned(),
                sdk_lockfile_sha256: runtime::sha256_hex(&artifact_bytes),
            }
            .compute_abi_hash()
        });
        let bundle_sha256 =
            bundle_sha256_opt.unwrap_or_else(|| runtime::sha256_hex(&artifact_bytes));
        let default_std_name = match std::env::consts::OS {
            "macos" => format!("libstd-{abi_hash}.dylib"),
            "windows" => format!("std-{abi_hash}.dll"),
            _ => format!("libstd-{abi_hash}.so"),
        };
        let soname = std_soname_opt.unwrap_or_else(|| default_std_name.clone());
        let filename = soname.clone();
        let (sdk_soname, sdk_filename) = if shared_runtime {
            let default_sdk = match std::env::consts::OS {
                "macos" => format!("libcordis_plugin_sdk-{abi_hash}.dylib"),
                "windows" => format!("cordis_plugin_sdk_{abi_hash}.dll"),
                _ => format!("libcordis_plugin_sdk-{abi_hash}.so"),
            };
            let s = sdk_soname_opt.unwrap_or(default_sdk);
            (Some(s.clone()), Some(s))
        } else {
            (None, None)
        };
        Some(runtime::RuntimeDeps {
            abi_hash,
            bundle_sha256,
            soname,
            filename,
            sdk_soname,
            sdk_filename,
            url: runtime_url_opt,
        })
    } else {
        None
    };

    bundle.upsert_artifact(BundleArtifact {
        target: target.clone(),
        abi,
        triple,
        entry: rel_entry.clone(),
        artifact_digest: digest.clone(),
        required_caps,
        runtime_deps,
    });
    if target == "wasm" && wasm_cfg != WasmBuildConfig::default() {
        bundle.extensions.extend(wasm_cfg.bundle_extensions());
    }
    bundle.validate()?;

    let artifact_rel = Path::new("artifacts").join(&target);
    let canon_dest_parent = ensure_confined_dir(&canon_bundle_dir, &artifact_rel)
        .map_err(|e| format!("artifact destination error: {e}"))?;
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
        let artifact_mode = if target == "native" { 0o755 } else { 0o644 };
        set_temp_file_mode(&tmp, artifact_mode, &dest_path)?;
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
        reject_symlink_components(&canon_plugin, rel_path).map_err(|e| {
            format!(
                "locales directory '{}' must not traverse symlinks: {e}",
                rel_path.display()
            )
        })?;
        let src_locales = canon_plugin.join(rel_path);
        if src_locales.exists() {
            let canon_src = fs::canonicalize(&src_locales)
                .map_err(|e| format!("failed to canonicalize locales dir: {e}"))?;
            if !canon_src.starts_with(&canon_plugin) || canon_src == canon_plugin {
                return Err(format!(
                    "locales directory '{}' escapes plugin directory",
                    src_locales.display()
                ));
            }
            if canon_src.is_dir() {
                let canon_dst_locales = ensure_confined_dir(&canon_bundle_dir, rel_path)
                    .map_err(|e| format!("bundle locales directory error: {e}"))?;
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
                            set_temp_file_mode(&tmp, 0o644, &dst_file)?;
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

    if let Ok(meta) = fs::symlink_metadata(&bundle_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to overwrite symlink bundle manifest '{}'",
            bundle_path.display()
        ));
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
        set_temp_file_mode(&tmp, 0o644, &bundle_path)?;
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
    wasm_cfg: &WasmBuildConfig,
    shared_mode: Option<runtime::SharedRuntimeMode>,
    runtime_store: Option<&Path>,
) -> Result<(PathBuf, String, String, Vec<String>), String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(plugin_dir)
        .args(["build", "--message-format=json-render-diagnostics"]);
    if release {
        cmd.arg("--release");
    }
    let mut _wrapper_cfg_guard: Option<tempfile::NamedTempFile> = None;
    let (abi, triple, caps, profile_dir) = match target {
        "wasm" => {
            cmd.args(["--target", "wasm32-wasip2", "--features", "wasm"]);
            wasm_cfg.apply_to_cargo_command(&mut cmd, release);
            let profile = if release { "release" } else { "debug" };
            (
                "wasm-component-v1".to_owned(),
                "wasm32-wasip2".to_owned(),
                vec!["cordis:plugin/host@0.1.0".to_owned()],
                plugin_dir.join("target").join("wasm32-wasip2").join(profile),
            )
        }
        "native" => {
            if let Some(mode) = shared_mode {
                cmd.args(["--features", "native,cordis-plugin-sdk/shared-std"]);
                let store_dir = runtime_store
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                let sdk_meta_dir = store_dir.join("sdk-meta");
                let manifest = if mode == runtime::SharedRuntimeMode::SharedRuntime
                    && sdk_meta_dir.join("manifest.json").is_file()
                {
                    let raw = fs::read_to_string(sdk_meta_dir.join("manifest.json"))
                        .map_err(|e| format!("failed to read sdk-meta/manifest.json: {e}"))?;
                    let parsed: runtime::SdkMetaManifest = serde_json::from_str(&raw)
                        .map_err(|e| format!("invalid sdk-meta/manifest.json: {e}"))?;
                    runtime::validate_sdk_meta_host(&parsed, &current_host_triple())?;
                    Some(parsed)
                } else {
                    None
                };
                let cfg = runtime::RustcWrapperConfig {
                    mode,
                    store_dir,
                    sdk_meta_dir,
                    manifest,
                };
                let mut tmp = tempfile::NamedTempFile::new()
                    .map_err(|e| format!("failed to create RUSTC_WRAPPER config: {e}"))?;
                use std::io::Write as _;
                let cfg_json = serde_json::to_vec(&cfg).map_err(|e| e.to_string())?;
                tmp.write_all(&cfg_json).map_err(|e| e.to_string())?;
                if let Ok(exe) = std::env::current_exe() {
                    cmd.env("RUSTC_WRAPPER", exe);
                    cmd.env(runtime::ENV_RUSTC_WRAPPER_CONFIG, tmp.path());
                    cmd.env(runtime::ENV_RUSTC_WRAPPER_ACTIVE, "1");
                }
                _wrapper_cfg_guard = Some(tmp);
            } else {
                cmd.args(["--features", "native"]);
            }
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
    let preferred = plugin_dir.join(format!("build/libplugin.{}", std::env::consts::DLL_EXTENSION));
    let artifact = if preferred.is_file() {
        preferred
    } else {
        ["so", "dylib", "dll"]
            .into_iter()
            .map(|ext| plugin_dir.join(format!("build/libplugin.{ext}")))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                format!(
                    "expected C artifact '{}' was not produced",
                    preferred.display()
                )
            })?
    };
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
    let mut end_of_opts = false;
    let mut i = 0;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if end_of_opts {
            positional.push(args[i].clone());
            i += 1;
            continue;
        }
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
        print_matching_reasons(
            manifest,
            &diff.added_permissions,
            &locale,
            &external_catalog,
            requirement_matches_added_perm,
        );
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
        print_matching_reasons(
            manifest,
            &diff.added_hosts,
            &locale,
            &external_catalog,
            requirement_matches_added_host,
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
        print_matching_reasons(
            manifest,
            &diff.added_env,
            &locale,
            &external_catalog,
            requirement_matches_added_env,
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
        print_matching_reasons(
            manifest,
            &diff.added_paths,
            &locale,
            &external_catalog,
            requirement_matches_added_path,
        );
    }
    if diff.escalated_private_ips {
        println!("  + private_ips: true (escalated)");
    }
    if diff.escalated_private_listen {
        println!("  + private_listen: true (escalated)");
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
    let mut end_of_opts = false;
    let mut i = 0;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if end_of_opts {
            if path.is_some() {
                return Err(format!("unexpected extra argument '{}' for {cmd}", args[i]));
            }
            path = Some(PathBuf::from(&args[i]));
            i += 1;
            continue;
        }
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
    validate_semver_version(&manifest.version)?;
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

fn reject_symlink_components(root: &Path, rel: &Path) -> Result<(), String> {
    use std::path::Component;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(format!("refusing to traverse symlink '{}'", cur.display()));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => {
                        return Err(format!("failed to inspect '{}': {e}", cur.display()));
                    }
                }
            }
            _ => {
                return Err(format!(
                    "non-normal path component in '{}'",
                    rel.display()
                ));
            }
        }
    }
    Ok(())
}

fn ensure_confined_dir(canon_root: &Path, rel: &Path) -> Result<PathBuf, String> {
    use std::path::Component;
    let mut cur = canon_root.to_path_buf();
    let mut created_or_checked = false;
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                created_or_checked = true;
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(format!(
                                "refusing to traverse symlink directory '{}'",
                                cur.display()
                            ));
                        }
                        if !meta.is_dir() {
                            return Err(format!(
                                "expected directory at '{}'",
                                cur.display()
                            ));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        fs::create_dir(&cur).map_err(|err| {
                            format!("failed to create directory '{}': {err}", cur.display())
                        })?;
                    }
                    Err(e) => {
                        return Err(format!("failed to inspect '{}': {e}", cur.display()));
                    }
                }
            }
            _ => {
                return Err(format!(
                    "non-normal path component in '{}'",
                    rel.display()
                ));
            }
        }
    }
    if !created_or_checked {
        return Err("empty relative directory path".to_owned());
    }
    let canon = fs::canonicalize(&cur)
        .map_err(|e| format!("failed to canonicalize '{}': {e}", cur.display()))?;
    if !canon.starts_with(canon_root) || canon == canon_root {
        return Err(format!(
            "destination '{}' escapes confined directory '{}'",
            cur.display(),
            canon_root.display()
        ));
    }
    Ok(canon)
}

fn requirement_matches_added_perm(
    req: &cordis_plugin_abi::v1::PermissionRequirement,
    perm: &str,
) -> bool {
    let canon = cordis_permissions::normalize_permission_id(&req.domain);
    match canon.as_str() {
        "custom" => req
            .targets
            .iter()
            .any(|t| cordis_permissions::normalize_permission_id(t) == perm),
        "sys:exec" => {
            if req.targets.is_empty() {
                perm == "sys:exec"
            } else {
                req.targets.iter().any(|t| {
                    cordis_permissions::normalize_permission_id(&format!("sys:exec:{}", t.trim()))
                        == perm
                })
            }
        }
        "net:listen" => {
            perm == "net:listen"
                || req.targets.iter().any(|t| {
                    let norm = cordis_permissions::normalize_host(t);
                    format!("net:listen:{norm}") == perm
                })
        }
        _ => canon == perm,
    }
}

fn print_matching_reasons<F>(
    manifest: &PluginManifestFile,
    items: &BTreeSet<String>,
    locale: &str,
    catalog: &BTreeMap<String, String>,
    matches: F,
) where
    F: Fn(&cordis_plugin_abi::v1::PermissionRequirement, &str) -> bool,
{
    for item in items {
        let mut seen_reasons = BTreeSet::new();
        for req in manifest
            .permissions
            .required
            .iter()
            .chain(manifest.permissions.optional.iter())
            .filter(|req| matches(req, item))
        {
            let reason = resolve_with_catalog(&req.reason, locale, catalog);
            if !reason.is_empty() && seen_reasons.insert(reason.clone()) {
                println!(
                    "    - {}: {}",
                    sanitize_localized_display(item),
                    sanitize_localized_display(&reason)
                );
            }
        }
    }
}

fn requirement_matches_added_host(
    req: &cordis_plugin_abi::v1::PermissionRequirement,
    host: &str,
) -> bool {
    cordis_permissions::normalize_permission_id(&req.domain) == "net:connect"
        && req
            .targets
            .iter()
            .any(|t| cordis_permissions::normalize_host(t) == host)
}

fn requirement_matches_added_env(
    req: &cordis_plugin_abi::v1::PermissionRequirement,
    env_var: &str,
) -> bool {
    cordis_permissions::normalize_permission_id(&req.domain) == "env:read"
        && req.targets.iter().any(|t| t == env_var)
}

fn requirement_matches_added_path(
    req: &cordis_plugin_abi::v1::PermissionRequirement,
    path_entry: &str,
) -> bool {
    let canon = cordis_permissions::normalize_permission_id(&req.domain);
    matches!(canon.as_str(), "fs:read" | "fs:write")
        && req.targets.iter().any(|t| {
            format!(
                "{canon}:{}",
                normalize_lexical_path(Path::new(t.trim())).to_string_lossy()
            ) == path_entry
        })
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir | Component::CurDir) => {
                    stack.push(Component::ParentDir);
                }
            },
            other => stack.push(other),
        }
    }
    let mut out = PathBuf::new();
    for comp in stack {
        out.push(comp.as_os_str());
    }
    out
}

#[cfg(unix)]
fn set_temp_file_mode(tmp: &tempfile::NamedTempFile, mode: u32, dest: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|e| format!("failed to set permissions on '{}': {e}", dest.display()))
}

#[cfg(not(unix))]
fn set_temp_file_mode(
    _tmp: &tempfile::NamedTempFile,
    _mode: u32,
    _dest: &Path,
) -> Result<(), String> {
    Ok(())
}

fn strip_posix_locale_suffix(locale: &str) -> &str {
    let trimmed = locale.trim();
    let without_modifier = trimmed.split_once('@').map_or(trimmed, |(head, _)| head);
    let without_codeset = without_modifier
        .split_once('.')
        .map_or(without_modifier, |(head, _)| head);
    without_codeset.trim()
}

fn bcp47_fallback_candidates(locale: &str) -> Vec<String> {
    let norm = strip_posix_locale_suffix(locale)
        .replace('_', "-")
        .to_ascii_lowercase();
    let mut out = Vec::new();
    let mut push_unique = |tag: String| {
        if !tag.is_empty() && !out.contains(&tag) {
            out.push(tag);
        }
    };
    if !norm.is_empty()
        && norm
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        let mut cur = norm.as_str();
        loop {
            push_unique(cur.to_owned());
            match cur.rsplit_once('-') {
                Some((prefix, _)) if !prefix.is_empty() => cur = prefix,
                _ => break,
            }
        }
    }
    push_unique("default".to_owned());
    push_unique("en".to_owned());
    out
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
    // Enforce strict relative locales_dir to prevent path traversal.
    if validate_safe_relative_entry(dir_name).is_err() {
        return BTreeMap::new();
    }
    let Ok(canon_parent) = fs::canonicalize(parent) else {
        return BTreeMap::new();
    };
    if reject_symlink_components(&canon_parent, Path::new(dir_name)).is_err() {
        return BTreeMap::new();
    }
    let Ok(canon_locales_dir) = fs::canonicalize(canon_parent.join(dir_name)) else {
        return BTreeMap::new();
    };
    if !canon_locales_dir.starts_with(&canon_parent)
        || canon_locales_dir == canon_parent
        || !canon_locales_dir.is_dir()
    {
        return BTreeMap::new();
    }

    let Ok(entries) = fs::read_dir(&canon_locales_dir) else {
        return BTreeMap::new();
    };
    let mut dir_paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    dir_paths.sort();
    let mut available: BTreeMap<String, PathBuf> = BTreeMap::new();
    for path in dir_paths {
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let norm_stem = stem.trim().replace('_', "-").to_ascii_lowercase();
        available.entry(norm_stem).or_insert(path);
    }

    // Merge matching locale catalogs from lowest priority (`en` -> `default` -> ... -> exact tag)
    // so partial translations fall back per-key instead of dropping untranslated keys.
    let mut merged = BTreeMap::new();
    for tag in bcp47_fallback_candidates(locale).into_iter().rev() {
        let Some(candidate) = available.get(&tag) else {
            continue;
        };
        if let Ok(meta) = fs::symlink_metadata(candidate)
            && meta.file_type().is_symlink()
        {
            continue;
        }
        let Ok(canon_candidate) = fs::canonicalize(candidate) else {
            continue;
        };
        if !canon_candidate.starts_with(&canon_locales_dir) || !canon_candidate.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(canon_candidate) else {
            continue;
        };
        if let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(&raw) {
            merged.extend(map);
        }
    }
    merged
}

fn resolve_with_catalog(
    text: &cordis_plugin_abi::v1::LocalizedText,
    locale: &str,
    catalog: &BTreeMap<String, String>,
) -> String {
    let resolved = text.resolve(strip_posix_locale_suffix(locale));
    if let Some(key) = resolved.strip_prefix('$')
        && let Some(val) = catalog.get(key)
    {
        return val.clone();
    }
    resolved
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|e| format!("failed to write '{}': {e}", path.display()))
}

fn cmd_runtime(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") | None => {
            println!("{USAGE_RUNTIME}");
            Ok(ExitCode::SUCCESS)
        }
        Some("gc") => cmd_runtime_gc(&args[1..]),
        Some("fetch") => cmd_runtime_fetch(&args[1..]),
        Some(other) => Err(format!("unknown runtime subcommand '{other}'. {USAGE_RUNTIME}")),
    }
}

fn cmd_runtime_gc(args: &[String]) -> Result<ExitCode, String> {
    let mut store: Option<PathBuf> = None;
    let mut referenced: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut manifests: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => {
                println!("{USAGE_RUNTIME}");
                return Ok(ExitCode::SUCCESS);
            }
            "--store" => {
                store = Some(PathBuf::from(take_opt_value(args, &mut i, inline, "--store")?));
            }
            "--keep" => {
                referenced.insert(take_opt_value(args, &mut i, inline, "--keep")?);
            }
            "--manifest" => {
                manifests.push(PathBuf::from(take_opt_value(
                    args,
                    &mut i,
                    inline,
                    "--manifest",
                )?));
            }
            _ => return Err(format!("unknown option '{}'", args[i])),
        }
        i += 1;
    }

    let store_root = store.ok_or_else(|| format!("missing --store <dir>. {USAGE_RUNTIME}"))?;
    for manifest_path in manifests {
        let raw = fs::read_to_string(&manifest_path).map_err(|e| {
            format!("failed to read bundle manifest '{}': {e}", manifest_path.display())
        })?;
        let bundle: BundleManifest = serde_json::from_str(&raw).map_err(|e| {
            format!("failed to parse bundle manifest '{}': {e}", manifest_path.display())
        })?;
        for art in &bundle.artifacts {
            if let Some(ref rd) = art.runtime_deps {
                referenced.insert(rd.bundle_sha256.clone());
                referenced.insert(format!("{}/{}", rd.abi_hash, rd.bundle_sha256));
            }
        }
    }

    let summary = runtime::gc_runtime_store(&store_root, &referenced)?;
    println!(
        "Runtime GC complete: preserved={}, removed={}, reclaimed_bytes={}",
        summary.preserved.len(),
        summary.removed.len(),
        summary.reclaimed_bytes
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_runtime_fetch(args: &[String]) -> Result<ExitCode, String> {
    let mut store: Option<PathBuf> = None;
    let mut manifests: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => {
                println!("{USAGE_RUNTIME}");
                return Ok(ExitCode::SUCCESS);
            }
            "--store" => {
                store = Some(PathBuf::from(take_opt_value(args, &mut i, inline, "--store")?));
            }
            "--manifest" => {
                manifests.push(PathBuf::from(take_opt_value(
                    args,
                    &mut i,
                    inline,
                    "--manifest",
                )?));
            }
            _ => return Err(format!("unknown option '{}'", args[i])),
        }
        i += 1;
    }

    let store_root = store.ok_or_else(|| format!("missing --store <dir>. {USAGE_RUNTIME}"))?;
    if manifests.is_empty() {
        return Err(format!("missing --manifest <cordis.bundle.json>. {USAGE_RUNTIME}"));
    }
    let mut fetched_count = 0usize;
    for manifest_path in manifests {
        let raw = fs::read_to_string(&manifest_path).map_err(|e| {
            format!("failed to read bundle manifest '{}': {e}", manifest_path.display())
        })?;
        let bundle: BundleManifest = serde_json::from_str(&raw).map_err(|e| {
            format!("failed to parse bundle manifest '{}': {e}", manifest_path.display())
        })?;
        for art in &bundle.artifacts {
            if let Some(ref rd) = art.runtime_deps {
                let installed = runtime::fetch_and_install_runtime(&store_root, rd)?;
                println!("Verified runtime installed -> {}", installed.display());
                fetched_count += 1;
            }
        }
    }
    println!("Runtime fetch complete: verified={fetched_count}");
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod s2_runtime_tests {
    use super::*;
    use crate::runtime::{
        AbiHashInputs, RuntimeDeps, RustcWrapperConfig, SdkMetaCrateEntry, SdkMetaManifest,
        SharedRuntimeMode, fetch_and_install_runtime, gc_runtime_store, rewrite_rustc_args,
        sha256_hex, validate_sdk_meta_host,
    };

    fn sample_manifest() -> SdkMetaManifest {
        let abi_hash = AbiHashInputs {
            rustc_version: "rustc 1.98.1".to_owned(),
            std_svh: "deadbeef12345678".to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            panic_mode: "unwind".to_owned(),
            sdk_lockfile_sha256: "a".repeat(64),
        }
        .compute_abi_hash();
        SdkMetaManifest {
            host_triple: "x86_64-unknown-linux-gnu".to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            abi_hash: abi_hash.clone(),
            bundle_sha256: "b".repeat(64),
            rustc_version: "rustc 1.98.1".to_owned(),
            std_soname: "libstd-deadbeef12345678.so".to_owned(),
            sdk_soname: Some(format!("libcordis_plugin_sdk-{abi_hash}.so")),
            sdk_import_lib: Some(format!("cordis_plugin_sdk_{abi_hash}.dll.lib")),
            crates: vec![
                SdkMetaCrateEntry {
                    crate_name: "cordis_plugin_sdk".to_owned(),
                    kind: "dylib".to_owned(),
                    version: "0.6.1".to_owned(),
                    features: vec!["cdylib-export".to_owned(), "shared-runtime".to_owned()],
                    artifact_filename: format!("libcordis_plugin_sdk-{abi_hash}.so"),
                },
                SdkMetaCrateEntry {
                    crate_name: "serde".to_owned(),
                    kind: "rlib".to_owned(),
                    version: "1.0.219".to_owned(),
                    features: vec!["derive".to_owned()],
                    artifact_filename: "libserde-11223344.rlib".to_owned(),
                },
                SdkMetaCrateEntry {
                    crate_name: "cordis_plugin_macros".to_owned(),
                    kind: "proc-macro".to_owned(),
                    version: "0.6.1".to_owned(),
                    features: vec!["cdylib-export".to_owned()],
                    artifact_filename: "libcordis_plugin_macros-55667788.so".to_owned(),
                },
                SdkMetaCrateEntry {
                    crate_name: "serde_derive".to_owned(),
                    kind: "proc-macro".to_owned(),
                    version: "1.0.219".to_owned(),
                    features: vec![],
                    artifact_filename: "libserde_derive-99aabbcc.so".to_owned(),
                },
            ],
        }
    }

    #[test]
    fn rustc_wrapper_rewrites_target_and_proc_macro_externs_and_injects_dual_search_paths() {
        let manifest = sample_manifest();
        let store_dir = PathBuf::from("/opt/cordis/runtimes/0123456789abcdef/bbb");
        let sdk_meta_dir = store_dir.join("sdk-meta");
        let cfg = RustcWrapperConfig {
            mode: SharedRuntimeMode::SharedRuntime,
            store_dir: store_dir.clone(),
            sdk_meta_dir: sdk_meta_dir.clone(),
            manifest: Some(manifest.clone()),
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
            "serde_derive=/tmp/target/deps/libserde_derive-old.so",
            "--extern",
            "uuid=/tmp/target/deps/libuuid-keep.rlib",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let rewritten = rewrite_rustc_args(&raw_args, &cfg);

        // Target dylib -> store_dir
        assert!(rewritten.contains(&format!(
            "cordis_plugin_sdk={}/libcordis_plugin_sdk-{}.so",
            store_dir.display(),
            manifest.abi_hash
        )));
        // Target rlib with modifier -> sdk_meta_dir
        assert!(rewritten.contains(&format!(
            "noprelude:serde={}/libserde-11223344.rlib",
            sdk_meta_dir.display()
        )));
        // Proc-macros -> sdk_meta_dir
        assert!(rewritten.contains(&format!(
            "--extern=cordis_plugin_macros={}/libcordis_plugin_macros-55667788.so",
            sdk_meta_dir.display()
        )));
        assert!(rewritten.contains(&format!(
            "serde_derive={}/libserde_derive-99aabbcc.so",
            sdk_meta_dir.display()
        )));
        // Unlisted third-party crate untouched
        assert!(rewritten.contains(&"uuid=/tmp/target/deps/libuuid-keep.rlib".to_owned()));
        // Dual `-L dependency=` paths injected
        assert!(rewritten.contains(&format!("dependency={}", sdk_meta_dir.display())));
        assert!(rewritten.contains(&format!("dependency={}", store_dir.display())));
        // `-C prefer-dynamic` injected exactly once
        assert_eq!(
            rewritten.iter().filter(|a| a.as_str() == "prefer-dynamic").count(),
            1
        );
    }

    #[test]
    fn rustc_wrapper_skips_build_scripts_and_proc_macro_crate_builds_and_injects_macos_rpath() {
        let manifest = sample_manifest();
        let cfg = RustcWrapperConfig {
            mode: SharedRuntimeMode::SharedRuntime,
            store_dir: PathBuf::from("/store"),
            sdk_meta_dir: PathBuf::from("/store/sdk-meta"),
            manifest: Some(manifest),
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

        let proc_macro_build: Vec<String> = vec![
            "--crate-name",
            "my_macros",
            "--crate-type",
            "proc-macro",
            "--extern",
            "serde=/old/libserde.rlib",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(rewrite_rustc_args(&proc_macro_build, &cfg), proc_macro_build);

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
            out.iter().filter(|a| a.as_str() == "prefer-dynamic").count(),
            1
        );
    }

    #[test]
    fn host_triple_mismatch_fails_fast_directing_to_shared_std() {
        let manifest = sample_manifest();
        let err = validate_sdk_meta_host(&manifest, "aarch64-apple-darwin")
            .expect_err("mismatched host triple must fail fast");
        assert!(err.contains("--shared-std"));
    }

    #[test]
    fn runtime_fetch_verifies_sha256_and_gc_reclaims_unreferenced_hashes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mirror_dir = tmp.path().join("mirror");
        let store_dir = tmp.path().join("store");
        fs::create_dir_all(&mirror_dir).unwrap();

        let payload_a = b"shared-runtime-a-bytes".to_vec();
        let sha_a = sha256_hex(&payload_a);
        let file_a = mirror_dir.join("rt_a.bin");
        fs::write(&file_a, &payload_a).unwrap();

        let payload_b = b"shared-runtime-b-bytes".to_vec();
        let sha_b = sha256_hex(&payload_b);
        let file_b = mirror_dir.join("rt_b.bin");
        fs::write(&file_b, &payload_b).unwrap();

        let deps_a = RuntimeDeps {
            abi_hash: "1111111111111111".to_owned(),
            bundle_sha256: sha_a.clone(),
            soname: "libstd-a.so".to_owned(),
            filename: "libstd-a.so".to_owned(),
            sdk_soname: None,
            sdk_filename: None,
            url: Some(format!("file://{}", file_a.display())),
        };
        let deps_b = RuntimeDeps {
            abi_hash: "2222222222222222".to_owned(),
            bundle_sha256: sha_b.clone(),
            soname: "libstd-b.so".to_owned(),
            filename: "libstd-b.so".to_owned(),
            sdk_soname: None,
            sdk_filename: None,
            url: Some(format!("file://{}", file_b.display())),
        };

        // Tampered payload MUST be rejected before touching the store.
        let mut tampered = deps_a.clone();
        tampered.bundle_sha256 = "0".repeat(64);
        let err = fetch_and_install_runtime(&store_dir, &tampered)
            .expect_err("tampered payload must fail SHA-256 verification");
        assert!(err.contains("SHA-256"));
        assert!(!store_dir.join("runtimes/1111111111111111").exists());

        // Valid fetch commits atomically into hash-addressed layout.
        let dir_a = fetch_and_install_runtime(&store_dir, &deps_a).expect("fetch A");
        let dir_b = fetch_and_install_runtime(&store_dir, &deps_b).expect("fetch B");
        assert!(dir_a.join("libstd-a.so").is_file());
        assert!(dir_b.join("libstd-b.so").is_file());

        // GC keeping only A reclaims B while preserving A.
        let mut keep = std::collections::HashSet::new();
        keep.insert(sha_a.clone());
        let summary = gc_runtime_store(&store_dir, &keep).expect("gc");
        assert_eq!(summary.preserved, vec![format!("1111111111111111/{sha_a}")]);
        assert_eq!(summary.removed, vec![format!("2222222222222222/{sha_b}")]);
        assert!(dir_a.is_dir());
        assert!(!dir_b.exists());
    }
}
