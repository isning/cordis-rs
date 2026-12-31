//! `cordis plugin inspect` (and `cordis inspect`) — inspect a `cordis.plugin.json` or `cordis.bundle.json`.

use cordis_bundle::WasmBundleExtension;
use cordis_permissions_contract::PermissionRequirement;

use crate::cmd::{
    load_locale_catalog, load_manifest_or_bundle, parse_single_path_and_locale,
    resolve_with_catalog,
};

/// Prints usage help for `cordis plugin inspect`.
pub fn print_help() {
    println!(
        "\
cordis plugin inspect — inspect a plugin or bundle manifest

USAGE:
    cordis plugin inspect <manifest-or-bundle.json> [OPTIONS]
    cordis inspect <manifest-or-bundle.json> [OPTIONS]

OPTIONS:
    -l, --locale <tag>    Locale for localized permission text (default: en)
    -h, --help            Print this help message"
    );
}

/// Dispatches `cordis plugin <subcommand>`.
pub fn run_plugin_group(args: &[String]) -> Result<(), String> {
    let Some((sub, rest)) = args.split_first() else {
        print_help();
        return Err("missing subcommand for cordis plugin (expected 'inspect')".to_owned());
    };
    match sub.as_str() {
        "-h" | "--help" => {
            print_help();
            Ok(())
        }
        "inspect" => run(rest),
        other => Err(format!(
            "unknown plugin subcommand '{other}' (expected 'inspect')"
        )),
    }
}

/// Executes `cordis inspect` / `cordis plugin inspect`.
pub fn run(args: &[String]) -> Result<(), String> {
    let Some((path, locale)) = parse_single_path_and_locale(args, "inspect")? else {
        print_help();
        return Ok(());
    };

    let loaded = load_manifest_or_bundle(&path)?;
    let catalog = load_locale_catalog(&path, loaded.manifest.locales.as_ref(), &locale);

    println!("Plugin:  {}", loaded.manifest.plugin_id);
    println!("Version: {}", loaded.manifest.version);

    if let Some(ref bundle) = loaded.bundle {
        println!("Bundle:  schema v{}", bundle.bundle_schema);
        println!("Host:    {}", bundle.host_compat);
        println!("Bundle Artifacts ({}):", bundle.artifacts.len());
        for art in &bundle.artifacts {
            println!(
                "  - {} target={} abi={} entry={} digest={}",
                art.kind,
                art.triple,
                art.abi,
                cordis_permissions_contract::sanitize_localized_display(art.entry.as_str()),
                art.artifact_digest
                    .map_or_else(|| "unsealed".to_owned(), |d| d.to_string())
            );
            if let Some(ref deps) = art.runtime_deps {
                println!(
                    "    runtime_deps: abi_hash={} bundle_sha256={} soname={} filename={}",
                    deps.abi_hash,
                    deps.bundle_sha256.as_hex(),
                    cordis_permissions_contract::sanitize_localized_display(&deps.soname),
                    cordis_permissions_contract::sanitize_localized_display(deps.filename.as_str())
                );
            }
        }
        if let Some(wasm_val) = bundle.extensions.get("wasm")
            && let Ok(wasm) = serde_json::from_value::<WasmBundleExtension>(wasm_val.clone())
        {
            println!(
                "Wasm Extension: stack={}B opt={} max_mem={}B hibernatable={} cache_cwasm={}",
                wasm.stack_size_bytes,
                wasm.opt_level,
                wasm.max_memory_bytes,
                wasm.hibernatable,
                wasm.cache_compiled_module
            );
        }
    }

    println!("Defines ({}):", loaded.manifest.permissions.defines.len());
    for def in &loaded.manifest.permissions.defines {
        let desc = resolve_with_catalog(&def.description, &locale, &catalog);
        println!("  - {}: {}", def.name, desc);
    }

    println!(
        "Required Permissions ({}):",
        loaded.manifest.permissions.required.len()
    );
    for req in &loaded.manifest.permissions.required {
        print_requirement(req, &locale, &catalog);
    }

    if !loaded.manifest.permissions.optional.is_empty() {
        println!(
            "Optional Permissions ({}):",
            loaded.manifest.permissions.optional.len()
        );
        for req in &loaded.manifest.permissions.optional {
            print_requirement(req, &locale, &catalog);
        }
    }

    Ok(())
}

fn print_requirement(
    req: &PermissionRequirement,
    locale: &str,
    catalog: &std::collections::BTreeMap<String, String>,
) {
    let reason = resolve_with_catalog(req.reason(), locale, catalog);
    let private_flag = match req {
        PermissionRequirement::NetConnect {
            allow_private_ips: true,
            ..
        } => " [allow_private_ips]",
        _ => "",
    };
    if reason.is_empty() {
        println!(
            "  - {}{} targets={:?}",
            req.domain(),
            private_flag,
            req.targets()
        );
    } else {
        println!(
            "  - {}{} targets={:?} — {}",
            req.domain(),
            private_flag,
            req.targets(),
            reason
        );
    }
}
