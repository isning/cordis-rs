//! `cordis perms` — diff, check, and approve plugin permissions in `cordis.permissions.lock.json`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cordis_bundle::{MAX_BUNDLE_MANIFEST_BYTES, safe_fs};
use cordis_permissions::{PermissionLockfile, diff_lock_entries, lock_entry_from_entitlements};
use cordis_permissions_contract::{
    FsAccessMode, FsScopeRule, PermissionEntitlements, PermissionRequirement,
};

use crate::cmd::{
    LoadedInput, load_locale_catalog, load_manifest_or_bundle, resolve_with_catalog,
    split_long_flag, take_opt_value,
};

/// Prints usage help for `cordis perms`.
pub fn print_help() {
    println!(
        "\
cordis perms — audit, diff, and approve declarative plugin permissions

USAGE:
    cordis perms diff <lockfile.json> <manifest-or-bundle.json> [OPTIONS]
    cordis perms check <manifest-or-bundle.json> [OPTIONS]
    cordis perms approve <manifest-or-bundle.json> [OPTIONS]

OPTIONS:
        --lockfile <path>    Path to permissions lockfile (default: ./cordis.permissions.lock.json)
    -l, --locale <tag>       Locale for localized permission text (default: en)
    -y, --yes                Approve without interactive prompt (for approve)
    -h, --help               Print this help message"
    );
}

/// Executes `cordis perms`, returning exit code 2 when privilege escalation requires re-approval.
pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some((sub, rest)) = args.split_first() else {
        print_help();
        return Err(
            "missing subcommand for cordis perms (expected 'diff', 'check', or 'approve')"
                .to_owned(),
        );
    };
    match sub.as_str() {
        "-h" | "--help" => {
            print_help();
            Ok(ExitCode::SUCCESS)
        }
        "diff" => run_diff(rest),
        "check" => run_check(rest),
        "approve" => {
            run_approve(rest)?;
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!(
            "unknown perms subcommand '{other}' (expected 'diff', 'check', or 'approve')"
        )),
    }
}

struct PermsArgs {
    manifest_path: PathBuf,
    lockfile_path: PathBuf,
    locale: String,
    yes: bool,
}

fn parse_diff_args(args: &[String]) -> Result<Option<PermsArgs>, String> {
    let mut positionals: Vec<PathBuf> = Vec::new();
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
            positionals.push(PathBuf::from(&args[i]));
            i += 1;
            continue;
        }
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => return Ok(None),
            "-l" | "--locale" => {
                locale = take_opt_value(args, &mut i, inline, "--locale")?;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{}'", args[i]));
            }
            other => positionals.push(PathBuf::from(other)),
        }
        i += 1;
    }

    if positionals.len() != 2 {
        return Err(
            "cordis perms diff requires <lockfile.json> <manifest-or-bundle.json>".to_owned(),
        );
    }
    Ok(Some(PermsArgs {
        lockfile_path: positionals.remove(0),
        manifest_path: positionals.remove(0),
        locale,
        yes: false,
    }))
}

fn parse_single_perms_args(args: &[String], sub: &str) -> Result<Option<PermsArgs>, String> {
    let mut manifest_path: Option<PathBuf> = None;
    let mut lockfile_path = PathBuf::from("cordis.permissions.lock.json");
    let mut locale = "en".to_owned();
    let mut yes = false;
    let mut end_of_opts = false;

    let mut i = 0;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if end_of_opts {
            if manifest_path.is_some() {
                return Err(format!("unexpected extra argument '{}'", args[i]));
            }
            manifest_path = Some(PathBuf::from(&args[i]));
            i += 1;
            continue;
        }
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => return Ok(None),
            "--lockfile" => {
                lockfile_path = PathBuf::from(take_opt_value(args, &mut i, inline, "--lockfile")?);
            }
            "-l" | "--locale" => {
                locale = take_opt_value(args, &mut i, inline, "--locale")?;
            }
            "-y" | "--yes" if inline.is_none() => {
                yes = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{}'", args[i]));
            }
            other => {
                if manifest_path.is_some() {
                    return Err(format!("unexpected extra argument '{other}'"));
                }
                manifest_path = Some(PathBuf::from(other));
            }
        }
        i += 1;
    }

    let manifest_path =
        manifest_path.ok_or_else(|| format!("missing manifest path for cordis perms {sub}"))?;
    Ok(Some(PermsArgs {
        manifest_path,
        lockfile_path,
        locale,
        yes,
    }))
}

fn load_lockfile_if_exists(path: &Path) -> Result<PermissionLockfile, String> {
    if let Err(err) = std::fs::symlink_metadata(path)
        && err.kind() == std::io::ErrorKind::NotFound
    {
        return Ok(PermissionLockfile::default());
    }
    let bytes = safe_fs::read_regular_file_bounded(
        path,
        MAX_BUNDLE_MANIFEST_BYTES,
        safe_fs::SymlinkPolicy::NoFollow,
    )
    .map_err(|e| format!("failed to read lockfile '{}': {e}", path.display()))?;
    let lockfile: PermissionLockfile = serde_json::from_slice(&bytes)
        .map_err(|e| format!("failed to parse lockfile '{}': {e}", path.display()))?;
    lockfile
        .validate()
        .map_err(|e| format!("invalid lockfile '{}': {e}", path.display()))?;
    Ok(lockfile)
}

fn save_lockfile_atomic(path: &Path, lockfile: &PermissionLockfile) -> Result<(), String> {
    lockfile.validate().map_err(|e| {
        format!(
            "refusing to persist invalid lockfile '{}': {e}",
            path.display()
        )
    })?;
    safe_fs::ensure_parent_dirs_nofollow(path).map_err(|e| {
        format!(
            "failed to create parent directory for '{}': {e}",
            path.display()
        )
    })?;
    let json = serde_json::to_string_pretty(lockfile)
        .map_err(|e| format!("failed to serialize lockfile: {e}"))?;
    safe_fs::write_file_atomic(path, format!("{json}\n").as_bytes(), 0o600)
        .map_err(|e| format!("failed to persist lockfile '{}': {e}", path.display()))
}

fn artifact_digest_for_lock(loaded: &LoadedInput) -> String {
    loaded
        .bundle
        .as_ref()
        .and_then(cordis_bundle::BundleManifest::primary_digest)
        .map_or_else(|| loaded.manifest.version.clone(), |d| d.to_string())
}

fn run_diff_core(opts: &PermsArgs) -> Result<ExitCode, String> {
    let loaded = load_manifest_or_bundle(&opts.manifest_path)?;
    let catalog = load_locale_catalog(
        &opts.manifest_path,
        loaded.manifest.locales.as_ref(),
        &opts.locale,
    );
    let lockfile = load_lockfile_if_exists(&opts.lockfile_path)?;
    let desired = lock_entry_from_entitlements(
        &loaded.manifest.plugin_id,
        artifact_digest_for_lock(&loaded),
        &loaded.manifest.permissions,
    )
    .map_err(|e| e.to_string())?;
    let existing = lockfile.plugins.get(&loaded.manifest.plugin_id);
    let diff = diff_lock_entries(existing, &desired);

    if diff.requires_reapproval() {
        println!(
            "REAPPROVAL_REQUIRED: plugin '{}' escalated permissions relative to '{}'",
            loaded.manifest.plugin_id,
            opts.lockfile_path.display()
        );
        for perm in &diff.added_permissions {
            let safe_perm = cordis_permissions_contract::sanitize_localized_display(perm);
            println!("  + permission: {safe_perm}");
        }
        for host in &diff.added_hosts {
            let safe_host = cordis_permissions_contract::sanitize_localized_display(host);
            if let Some(reason) =
                find_host_reason(&loaded.manifest.permissions, host, &opts.locale, &catalog)
            {
                println!("  + host: {safe_host}: {reason}");
            } else {
                println!("  + host: {safe_host}");
            }
        }
        for env in &diff.added_env {
            let safe_env = cordis_permissions_contract::sanitize_localized_display(env);
            if let Some(reason) =
                find_env_reason(&loaded.manifest.permissions, env, &opts.locale, &catalog)
            {
                println!("  + env: {safe_env}: {reason}");
            } else {
                println!("  + env: {safe_env}");
            }
        }
        for rule in &diff.added_paths {
            let norm_path = normalize_fs_target_rel(&rule.path.to_string_lossy());
            let scope_id = cordis_permissions_contract::sanitize_localized_display(&format!(
                "{}:{}",
                rule.mode.permission_id(),
                norm_path.display()
            ));
            if let Some(reason) =
                find_path_reason(&loaded.manifest.permissions, rule, &opts.locale, &catalog)
            {
                println!("  + path: {scope_id}: {reason}");
            } else {
                println!("  + path: {scope_id}");
            }
        }
        if diff.escalated_private_ips {
            println!("  + allow_private_ips escalated to true");
        }
        if diff.escalated_private_listen {
            println!("  + private_listen: true (escalated)");
        }
        for req in &loaded.manifest.permissions.required {
            let reason = resolve_with_catalog(req.reason(), &opts.locale, &catalog);
            if !reason.is_empty() {
                println!("  reason ({}): {}", req.domain(), reason);
            }
        }
        Ok(ExitCode::from(2))
    } else {
        println!(
            "OK: plugin '{}' permissions are approved in '{}'.",
            loaded.manifest.plugin_id,
            opts.lockfile_path.display()
        );
        Ok(ExitCode::SUCCESS)
    }
}

fn run_diff(args: &[String]) -> Result<ExitCode, String> {
    let Some(opts) = parse_diff_args(args)? else {
        print_help();
        return Ok(ExitCode::SUCCESS);
    };
    run_diff_core(&opts)
}

fn run_check(args: &[String]) -> Result<ExitCode, String> {
    let Some(opts) = parse_single_perms_args(args, "check")? else {
        print_help();
        return Ok(ExitCode::SUCCESS);
    };
    run_diff_core(&opts)
}

fn run_approve(args: &[String]) -> Result<(), String> {
    let Some(opts) = parse_single_perms_args(args, "approve")? else {
        print_help();
        return Ok(());
    };
    let loaded = load_manifest_or_bundle(&opts.manifest_path)?;
    let mut lockfile = load_lockfile_if_exists(&opts.lockfile_path)?;
    let entry = lock_entry_from_entitlements(
        &loaded.manifest.plugin_id,
        artifact_digest_for_lock(&loaded),
        &loaded.manifest.permissions,
    )
    .map_err(|e| e.to_string())?;
    if !opts.yes {
        let existing = lockfile.plugins.get(&loaded.manifest.plugin_id);
        let diff = diff_lock_entries(existing, &entry);
        println!(
            "Permissions requested by plugin '{}':",
            loaded.manifest.plugin_id
        );
        for perm in &diff.added_permissions {
            println!(
                "  + permission: {}",
                cordis_permissions_contract::sanitize_localized_display(perm)
            );
        }
        for host in &diff.added_hosts {
            println!(
                "  + host: {}",
                cordis_permissions_contract::sanitize_localized_display(host)
            );
        }
        for env in &diff.added_env {
            println!(
                "  + env: {}",
                cordis_permissions_contract::sanitize_localized_display(env)
            );
        }
        for rule in &diff.added_paths {
            println!(
                "  + path: {}:{}",
                rule.mode.permission_id(),
                cordis_permissions_contract::sanitize_localized_display(
                    &rule.path.to_string_lossy()
                )
            );
        }
        if diff.escalated_private_ips {
            println!("  + allow_private_ips: true");
        }
        if diff.escalated_private_listen {
            println!("  + allow_private_listen: true");
        }
        print!(
            "Approve permissions for '{}' and write '{}'? [y/N]: ",
            loaded.manifest.plugin_id,
            opts.lockfile_path.display()
        );
        std::io::stdout()
            .flush()
            .map_err(|e| format!("failed to flush stdout: {e}"))?;
        let mut answer = String::new();
        let bytes = std::io::stdin()
            .read_line(&mut answer)
            .map_err(|e| format!("failed to read confirmation from stdin: {e}"))?;
        let accepted =
            bytes > 0 && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
        if !accepted {
            return Err(
                "permission approval cancelled (pass -y/--yes for non-interactive approval)"
                    .to_owned(),
            );
        }
    }
    lockfile
        .plugins
        .insert(loaded.manifest.plugin_id.clone(), entry);
    save_lockfile_atomic(&opts.lockfile_path, &lockfile)?;
    println!(
        "Approved permissions for '{}' in '{}'.",
        loaded.manifest.plugin_id,
        opts.lockfile_path.display()
    );
    Ok(())
}

fn normalize_fs_target_rel(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let mut out = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            std::path::Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            std::path::Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            std::path::Component::Normal(seg) => out.push(seg),
            std::path::Component::CurDir | std::path::Component::ParentDir => {}
        }
    }
    out
}

fn find_host_reason(
    entitlements: &PermissionEntitlements,
    host: &str,
    locale: &str,
    catalog: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let host_lc = host.trim().to_ascii_lowercase();
    for req in entitlements
        .required
        .iter()
        .chain(entitlements.optional.iter())
    {
        if let PermissionRequirement::NetConnect {
            targets, reason, ..
        } = req
            && targets
                .iter()
                .any(|t| t.trim().to_ascii_lowercase() == host_lc)
        {
            let resolved = resolve_with_catalog(reason, locale, catalog);
            if !resolved.is_empty() {
                return Some(resolved);
            }
        }
    }
    None
}

fn find_env_reason(
    entitlements: &PermissionEntitlements,
    env: &str,
    locale: &str,
    catalog: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    for req in entitlements
        .required
        .iter()
        .chain(entitlements.optional.iter())
    {
        if let PermissionRequirement::EnvRead { targets, reason } = req
            && targets.iter().any(|t| t == env)
        {
            let resolved = resolve_with_catalog(reason, locale, catalog);
            if !resolved.is_empty() {
                return Some(resolved);
            }
        }
    }
    None
}

fn find_path_reason(
    entitlements: &PermissionEntitlements,
    rule: &FsScopeRule,
    locale: &str,
    catalog: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    for req in entitlements
        .required
        .iter()
        .chain(entitlements.optional.iter())
    {
        let matched = match (rule.mode, req) {
            (FsAccessMode::Read, PermissionRequirement::FsRead { targets, reason }) => {
                Some((targets, reason))
            }
            (FsAccessMode::Write, PermissionRequirement::FsWrite { targets, reason }) => {
                Some((targets, reason))
            }
            _ => None,
        };
        if let Some((targets, reason)) = matched
            && targets.iter().any(|t| {
                normalize_fs_target_rel(t) == normalize_fs_target_rel(&rule.path.to_string_lossy())
            })
        {
            let resolved = resolve_with_catalog(reason, locale, catalog);
            if !resolved.is_empty() {
                return Some(resolved);
            }
        }
    }
    None
}
