//! `cordis new` — scaffold a new Rust or C Cordis plugin project.

use std::fs;
use std::path::{Path, PathBuf};

use cordis_permissions_contract::{
    PERMISSIONS_SCHEMA_VERSION, validate_custom_permission_id, validate_plugin_id,
};

use crate::cmd::{split_long_flag, take_opt_value, write_file};

const VENDORED_CORDIS_ABI_H: &str =
    include_str!("../../../../crates/cordis-plugin-abi/include/cordis_abi.h");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateKind {
    Rust,
    C,
}

/// Prints usage help for `cordis new`.
pub fn print_help() {
    println!(
        "\
cordis new — scaffold a new Cordis plugin project

USAGE:
    cordis new <plugin-id> [OPTIONS]

OPTIONS:
    -o, --out <parent-dir>     Parent directory in which to create <plugin-id> (default: .)
    -d, --dir <path>           Exact output directory (overrides --out)
    -t, --template <rust|c>    Project template language (default: rust)
        --force                Allow scaffolding into an existing non-empty directory
    -h, --help                 Print this help message"
    );
}

/// Executes `cordis new`.
pub fn run(args: &[String]) -> Result<(), String> {
    let mut plugin_id: Option<String> = None;
    let mut out_parent: Option<PathBuf> = None;
    let mut exact_dir: Option<PathBuf> = None;
    let mut template = TemplateKind::Rust;
    let mut force = false;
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
                print_help();
                return Ok(());
            }
            "-o" | "--out" => {
                out_parent = Some(PathBuf::from(take_opt_value(
                    args, &mut i, inline, "--out",
                )?));
            }
            "-d" | "--dir" => {
                exact_dir = Some(PathBuf::from(take_opt_value(
                    args, &mut i, inline, "--dir",
                )?));
            }
            "-t" | "--template" => {
                let raw = take_opt_value(args, &mut i, inline, "--template")?;
                template = match raw.to_ascii_lowercase().as_str() {
                    "rust" | "rs" => TemplateKind::Rust,
                    "c" => TemplateKind::C,
                    other => {
                        return Err(format!(
                            "unsupported template '{other}' (expected 'rust' or 'c')"
                        ));
                    }
                };
            }
            "--force" if inline.is_none() => {
                force = true;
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

    let plugin_id = plugin_id.ok_or_else(|| "missing <plugin-id> for cordis new".to_owned())?;
    validate_plugin_id(&plugin_id).map_err(|e| format!("invalid plugin_id '{plugin_id}': {e}"))?;
    let provided_perm = format!("{plugin_id}:read");
    validate_custom_permission_id(&provided_perm)
        .map_err(|e| format!("invalid generated permission id '{provided_perm}': {e}"))?;

    let target_dir = if let Some(dir) = exact_dir {
        dir
    } else if let Some(parent) = out_parent {
        parent.join(&plugin_id)
    } else {
        PathBuf::from(&plugin_id)
    };

    match fs::symlink_metadata(&target_dir) {
        Ok(meta) => {
            if cordis_permissions_contract::is_symlink_or_reparse(&meta) {
                return Err(format!(
                    "refusing to scaffold into symlink or reparse point '{}'",
                    target_dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "target path '{}' exists and is not a directory",
                    target_dir.display()
                ));
            }
            if !force {
                let confined = cordis_bundle::safe_fs::ConfinedDir::open_root(&target_dir)
                    .map_err(|e| format!("failed to inspect '{}': {e}", target_dir.display()))?;
                let entries = confined
                    .read_entry_names()
                    .map_err(|e| format!("failed to read '{}': {e}", target_dir.display()))?;
                if !entries.is_empty() {
                    return Err(format!(
                        "target directory '{}' already exists and is not empty (pass --force to overwrite)",
                        target_dir.display()
                    ));
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed to stat target directory '{}': {err}",
                target_dir.display()
            ));
        }
    }

    fs::create_dir_all(target_dir.join("src"))
        .map_err(|e| format!("failed to create '{}': {e}", target_dir.display()))?;
    fs::create_dir_all(target_dir.join("locales"))
        .map_err(|e| format!("failed to create locales dir: {e}"))?;

    write_manifest_and_locales(&target_dir, &plugin_id, &provided_perm)?;
    match template {
        TemplateKind::Rust => write_rust_template(&target_dir, &plugin_id)?,
        TemplateKind::C => write_c_template(&target_dir, &plugin_id)?,
    }

    println!(
        "Created Cordis {} plugin '{}' in {}",
        match template {
            TemplateKind::Rust => "Rust",
            TemplateKind::C => "C",
        },
        plugin_id,
        target_dir.display()
    );
    Ok(())
}

fn write_manifest_and_locales(
    target_dir: &Path,
    plugin_id: &str,
    provided_perm: &str,
) -> Result<(), String> {
    let manifest = serde_json::json!({
        "plugin_id": plugin_id,
        "version": "0.1.0",
        "locales": "locales",
        "permissions": {
            "schema_version": PERMISSIONS_SCHEMA_VERSION,
            "defines": [
                {
                    "name": provided_perm,
                    "level": "normal",
                    "description": "$permissions.define.read"
                }
            ],
            "required": [
                {
                    "domain": "fs.read",
                    "targets": ["data"],
                    "reason": "$permissions.fs.read"
                }
            ],
            "optional": []
        }
    });
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("failed to serialize cordis.plugin.json: {e}"))?;
    write_file(
        &target_dir.join("cordis.plugin.json"),
        &format!("{manifest_json}\n"),
    )?;

    let en_locale = serde_json::json!({
        "permissions.define.read": format!("Read data managed by {plugin_id}"),
        "permissions.fs.read": "Read plugin configuration and state files from its data container."
    });
    let zh_locale = serde_json::json!({
        "permissions.define.read": format!("读取由 {plugin_id} 管理的数据"),
        "permissions.fs.read": "从插件数据容器中读取配置与状态文件"
    });
    write_file(
        &target_dir.join("locales/en.json"),
        &format!(
            "{}\n",
            serde_json::to_string_pretty(&en_locale)
                .map_err(|e| format!("failed to serialize en.json: {e}"))?
        ),
    )?;
    write_file(
        &target_dir.join("locales/zh-CN.json"),
        &format!(
            "{}\n",
            serde_json::to_string_pretty(&zh_locale)
                .map_err(|e| format!("failed to serialize zh-CN.json: {e}"))?
        ),
    )?;
    Ok(())
}

fn write_rust_template(target_dir: &Path, plugin_id: &str) -> Result<(), String> {
    let (pkg_name, crate_name) = crate::cmd::derive_rust_pkg_and_crate_name(plugin_id);
    let struct_name = to_pascal_case(plugin_id);

    let cargo_toml = format!(
        r#"[package]
name = "{pkg_name}"
version = "0.1.0"
edition = "2024"

[lib]
name = "{crate_name}"
crate-type = ["cdylib"]

[dependencies]
cordis-plugin-sdk = "0.6"
serde = {{ version = "1", features = ["derive"] }}
serde_json = "1"

[target.'cfg(target_arch = "wasm32")'.dependencies]
wit-bindgen = "0.57"

[profile.release]
lto = true
codegen-units = 1
opt-level = "z"
strip = "symbols"
panic = "abort"
"#
    );
    write_file(&target_dir.join("Cargo.toml"), &cargo_toml)?;

    let lib_rs = format!(
        r#"//! Cordis plugin `{plugin_id}`.

use cordis_plugin_sdk::{{BoxFuture, Context, CordisPluginEntry, PluginResult, export_plugin}};

#[derive(Default)]
pub struct {struct_name};

impl CordisPluginEntry for {struct_name} {{
    type Config = ();
    const NAME: &'static str = "{plugin_id}";
    const VERSION: &'static str = "0.1.0";

    fn apply(_ctx: Context, _config: Self::Config) -> BoxFuture<'static, PluginResult> {{
        Box::pin(async {{ Ok(()) }})
    }}
}}

export_plugin!({struct_name});
"#
    );
    write_file(&target_dir.join("src/lib.rs"), &lib_rs)?;
    Ok(())
}

fn write_c_template(target_dir: &Path, plugin_id: &str) -> Result<(), String> {
    fs::create_dir_all(target_dir.join("include"))
        .map_err(|e| format!("failed to create include dir: {e}"))?;
    write_file(
        &target_dir.join("include/cordis_abi.h"),
        VENDORED_CORDIS_ABI_H,
    )?;

    let makefile = r#"CC ?= cc
CFLAGS ?= -std=c11 -Wall -Wextra -Werror -O2

ifeq ($(OS),Windows_NT)
EXT := dll
SHLIB_CFLAGS :=
SHLIB_LDFLAGS := -shared
MKDIR_BUILD := if not exist build mkdir build
RM_BUILD := if exist build rmdir /s /q build
else
UNAME_S := $(shell uname -s)
ifeq ($(UNAME_S),Darwin)
EXT := dylib
SHLIB_CFLAGS := -fPIC
SHLIB_LDFLAGS := -dynamiclib
else
EXT := so
SHLIB_CFLAGS := -fPIC
SHLIB_LDFLAGS := -shared
endif
MKDIR_BUILD := mkdir -p build
RM_BUILD := rm -rf build
endif

TARGET := build/libplugin.$(EXT)

.PHONY: all clean

all: $(TARGET)

$(TARGET): src/plugin.c include/cordis_abi.h
	$(MKDIR_BUILD)
	$(CC) -Iinclude $(CPPFLAGS) $(SHLIB_CFLAGS) $(CFLAGS) $(SHLIB_LDFLAGS) $(LDFLAGS) -o $@ src/plugin.c

clean:
	$(RM_BUILD)
"#;
    write_file(&target_dir.join("Makefile"), makefile)?;

    let plugin_c = format!(
        r#"/* Cordis thin-waist C11 plugin: {plugin_id}
 * Read data managed by {plugin_id}.
 */
#include "cordis_abi.h"

#include <stdlib.h>
#include <string.h>

CORDIS_EXPORT void* cordis_alloc(size_t len);
CORDIS_EXPORT void cordis_free(void* ptr, size_t len);
CORDIS_EXPORT cordis_status_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* cfg_ptr,
    size_t cfg_len);
CORDIS_EXPORT cordis_status_t cordis_service_dispatch(
    const uint8_t* svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len);

CORDIS_EXPORT void* cordis_alloc(size_t len) {{
    if (len == 0) {{
        return NULL;
    }}
    return malloc(len);
}}

CORDIS_EXPORT void cordis_free(void* ptr, size_t len) {{
    (void)len;
    free(ptr);
}}

CORDIS_EXPORT cordis_status_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* cfg_ptr,
    size_t cfg_len) {{
    (void)host_ctx;
    (void)cfg_ptr;
    (void)cfg_len;
    return CORDIS_STATUS_OK;
}}

CORDIS_EXPORT cordis_status_t cordis_service_dispatch(
    const uint8_t* svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len) {{
    (void)svc_ptr;
    (void)svc_len;
    (void)codec;
    (void)req_ptr;
    (void)req_len;
    if (out_ptr != NULL) {{
        *out_ptr = NULL;
    }}
    if (out_len != NULL) {{
        *out_len = 0;
    }}
    return CORDIS_STATUS_NOT_FOUND;
}}
"#
    );
    write_file(&target_dir.join("src/plugin.c"), &plugin_c)?;
    Ok(())
}

fn to_pascal_case(input: &str) -> String {
    let mut out = String::new();
    for part in input.split(['-', '_', '.', ':']) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        out.push_str("CordisPlugin");
    } else {
        if out.as_bytes()[0].is_ascii_digit() {
            out.insert_str(0, "Cordis");
        }
        if !out.ends_with("Plugin") {
            out.push_str("Plugin");
        }
    }
    out
}
