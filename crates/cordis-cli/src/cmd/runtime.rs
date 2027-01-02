//! `cordis runtime` — manage the shared native runtime store (`gc`, `fetch`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis_bundle::{RuntimeDeps, RuntimeFetcher, RuntimeStore};
use cordis_permissions_contract::is_symlink_or_reparse;

use crate::cmd::{default_runtime_store_root, load_bundle, split_long_flag, take_opt_value};

/// Prints usage help for `cordis runtime`.
pub fn print_help() {
    println!(
        "\
cordis runtime — manage the content-addressed shared native runtime store

USAGE:
    cordis runtime <gc|fetch> [OPTIONS]

SUBCOMMANDS:
    gc       Sweep unreferenced runtime entries from the local runtime store
    fetch    Fetch and verify runtime_deps declared by a cordis.bundle.json

OPTIONS (gc):
        --store <dir>            Runtime store root (default: $CORDIS_RUNTIME_STORE or ~/.cordis/runtime-store)
        --manifests-dir <dir>    Directory containing installed cordis.bundle.json files (repeatable)
        --bundle <path>          Explicit referenced cordis.bundle.json path (repeatable)
        --prune-all              Explicitly sweep all cached runtimes (mutually exclusive with --bundle/--manifests-dir)
        --json                   Emit machine-readable JSON GcReport

OPTIONS (fetch):
    <bundle.json>                Path to cordis.bundle.json declaring runtime_deps
        --store <dir>            Runtime store root
        --mirror-root <dir>      Confined local directory root for file:// mirror URLs
        --allow-host <pattern>   Explicitly allowlisted host pattern (repeatable; required for remote http(s)://)
        --allow-private-ips      Allow connecting to private/loopback IPs (default: denied)
        --allow-insecure-http    Permit plaintext http:// URLs (default: HTTPS-only)"
    );
}

/// Executes `cordis runtime`.
pub fn run(args: &[String]) -> Result<(), String> {
    let Some((sub, rest)) = args.split_first() else {
        print_help();
        return Err("missing subcommand for cordis runtime (expected 'gc' or 'fetch')".to_owned());
    };
    match sub.as_str() {
        "-h" | "--help" => {
            print_help();
            Ok(())
        }
        "gc" => run_gc(rest),
        "fetch" => run_fetch(rest),
        other => Err(format!(
            "unknown runtime subcommand '{other}' (expected 'gc' or 'fetch')"
        )),
    }
}

fn run_gc(args: &[String]) -> Result<(), String> {
    let mut store_root: Option<PathBuf> = None;
    let mut manifests_dirs: Vec<PathBuf> = Vec::new();
    let mut bundle_paths: Vec<PathBuf> = Vec::new();
    let mut prune_all = false;
    let mut json_output = false;
    let mut end_of_opts = false;

    let mut i = 0;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if end_of_opts {
            return Err(format!(
                "unexpected positional argument '{}' for cordis runtime gc",
                args[i]
            ));
        }
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => {
                print_help();
                return Ok(());
            }
            "--store" => {
                store_root = Some(PathBuf::from(take_opt_value(
                    args, &mut i, inline, "--store",
                )?));
            }
            "--manifests-dir" => {
                manifests_dirs.push(PathBuf::from(take_opt_value(
                    args,
                    &mut i,
                    inline,
                    "--manifests-dir",
                )?));
            }
            "--bundle" => {
                bundle_paths.push(PathBuf::from(take_opt_value(
                    args, &mut i, inline, "--bundle",
                )?));
            }
            "--prune-all" if inline.is_none() => {
                prune_all = true;
            }
            "--json" if inline.is_none() => {
                json_output = true;
            }
            other => return Err(format!("unknown option '{other}' for cordis runtime gc")),
        }
        i += 1;
    }

    if prune_all && (!manifests_dirs.is_empty() || !bundle_paths.is_empty()) {
        return Err("--prune-all cannot be combined with --bundle or --manifests-dir".to_owned());
    }
    if !prune_all && manifests_dirs.is_empty() && bundle_paths.is_empty() {
        return Err(
            "cordis runtime gc requires at least one of --bundle, --manifests-dir, or --prune-all"
                .to_owned(),
        );
    }

    for dir in &manifests_dirs {
        collect_bundle_files(dir, &mut bundle_paths)?;
    }

    let mut referenced = HashSet::new();
    for path in &bundle_paths {
        let bundle = load_bundle(path)?;
        for art in &bundle.artifacts {
            if let Some(ref deps) = art.runtime_deps {
                referenced.insert(format!("{}/{}", deps.abi_hash, deps.bundle_sha256.as_hex()));
            }
        }
    }

    let store = RuntimeStore::new(store_root.unwrap_or_else(default_runtime_store_root));
    let report = store
        .gc(&referenced)
        .map_err(|e| format!("runtime gc failed: {e}"))?;

    if json_output {
        let serialized = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("failed to serialize GcReport: {e}"))?;
        println!("{serialized}");
    } else {
        println!(
            "Runtime store GC complete: preserved={}, removed={}, reclaimed={} bytes",
            report.preserved.len(),
            report.removed.len(),
            report.reclaimed_bytes
        );
    }
    Ok(())
}

fn collect_bundle_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let dir_meta = fs::symlink_metadata(dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "manifests directory '{}' does not exist (refusing to GC with incomplete reference set)",
                dir.display()
            )
        } else {
            format!("failed to stat manifests directory '{}': {e}", dir.display())
        }
    })?;
    if is_symlink_or_reparse(&dir_meta) {
        return Err(format!(
            "refusing symlinked manifests directory '{}'",
            dir.display()
        ));
    }
    if !dir_meta.is_dir() {
        return Err(format!(
            "manifests directory '{}' is not a directory",
            dir.display()
        ));
    }
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read manifests dir '{}': {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| {
            format!(
                "failed to read entry in manifests dir '{}': {e}",
                dir.display()
            )
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("failed to stat entry '{}': {e}", path.display()))?;
        if is_symlink_or_reparse(&meta) {
            return Err(format!(
                "refusing symlinked entry '{}' inside manifests directory '{}'",
                path.display(),
                dir.display()
            ));
        }
        if meta.is_dir() {
            let candidate = path.join("cordis.bundle.json");
            match fs::symlink_metadata(&candidate) {
                Ok(cand_meta) => {
                    if is_symlink_or_reparse(&cand_meta) {
                        return Err(format!(
                            "refusing symlinked bundle manifest '{}'",
                            candidate.display()
                        ));
                    }
                    if !cand_meta.is_file() {
                        return Err(format!(
                            "bundle manifest path '{}' is not a regular file",
                            candidate.display()
                        ));
                    }
                    out.push(candidate);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!(
                        "failed to stat bundle manifest '{}': {e}",
                        candidate.display()
                    ));
                }
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some("cordis.bundle.json") {
            if !meta.is_file() {
                return Err(format!(
                    "bundle manifest path '{}' is not a regular file",
                    path.display()
                ));
            }
            out.push(path);
        }
    }
    Ok(())
}

fn run_fetch(args: &[String]) -> Result<(), String> {
    let mut bundle_path: Option<PathBuf> = None;
    let mut store_root: Option<PathBuf> = None;
    let mut mirror_root: Option<PathBuf> = None;
    let mut allowed_hosts: Vec<String> = Vec::new();
    let mut allow_private_ips = false;
    let mut allow_insecure_http = false;
    let mut end_of_opts = false;

    let mut i = 0;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if end_of_opts {
            if bundle_path.is_some() {
                return Err(format!("unexpected extra argument '{}'", args[i]));
            }
            bundle_path = Some(PathBuf::from(&args[i]));
            i += 1;
            continue;
        }
        let (flag, inline) = split_long_flag(&args[i]);
        match flag {
            "-h" | "--help" if inline.is_none() => {
                print_help();
                return Ok(());
            }
            "--store" => {
                store_root = Some(PathBuf::from(take_opt_value(
                    args, &mut i, inline, "--store",
                )?));
            }
            "--mirror-root" => {
                mirror_root = Some(PathBuf::from(take_opt_value(
                    args,
                    &mut i,
                    inline,
                    "--mirror-root",
                )?));
            }
            "--allow-host" => {
                allowed_hosts.push(take_opt_value(args, &mut i, inline, "--allow-host")?);
            }
            "--allow-private-ips" if inline.is_none() => {
                allow_private_ips = true;
            }
            "--allow-insecure-http" if inline.is_none() => {
                allow_insecure_http = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option '{}'", args[i]));
            }
            other => {
                if bundle_path.is_some() {
                    return Err(format!("unexpected extra argument '{other}'"));
                }
                bundle_path = Some(PathBuf::from(other));
            }
        }
        i += 1;
    }

    let bundle_path = bundle_path
        .ok_or_else(|| "missing <bundle.json> path for cordis runtime fetch".to_owned())?;
    let bundle = load_bundle(&bundle_path)?;

    let deps_list: Vec<&RuntimeDeps> = bundle
        .artifacts
        .iter()
        .filter_map(|a| a.runtime_deps.as_ref())
        .collect();
    if deps_list.is_empty() {
        println!(
            "Bundle '{}' declares no shared runtime_deps; nothing to fetch.",
            bundle.plugin_id
        );
        return Ok(());
    }

    let store_path = store_root.unwrap_or_else(default_runtime_store_root);
    let fetcher = build_runtime_fetcher(
        &store_path,
        &deps_list,
        mirror_root,
        allowed_hosts,
        allow_private_ips,
        allow_insecure_http,
    )?;

    let store = RuntimeStore::new(store_path).with_fetcher(fetcher);

    for deps in deps_list {
        let dir = store
            .ensure_runtime(deps)
            .map_err(|e| format!("failed to fetch runtime {}: {e}", deps.abi_hash))?;
        println!(
            "Installed runtime {}/{} -> {}",
            deps.abi_hash,
            deps.bundle_sha256.as_hex(),
            dir.display()
        );
    }
    Ok(())
}

#[cfg(feature = "http-fetch")]
fn build_runtime_fetcher(
    store_path: &Path,
    deps_list: &[&RuntimeDeps],
    mirror_root: Option<PathBuf>,
    allowed_hosts: Vec<String>,
    allow_private_ips: bool,
    allow_insecure_http: bool,
) -> Result<Arc<dyn RuntimeFetcher>, String> {
    http_fetch::build_http_fetcher(
        store_path,
        deps_list,
        mirror_root,
        allowed_hosts,
        allow_private_ips,
        allow_insecure_http,
    )
}

#[cfg(not(feature = "http-fetch"))]
fn build_runtime_fetcher(
    _store_path: &Path,
    deps_list: &[&RuntimeDeps],
    mirror_root: Option<PathBuf>,
    allowed_hosts: Vec<String>,
    allow_private_ips: bool,
    allow_insecure_http: bool,
) -> Result<Arc<dyn RuntimeFetcher>, String> {
    if !allowed_hosts.is_empty() || allow_private_ips || allow_insecure_http {
        return Err(
            "remote HTTP/HTTPS options (--allow-host, --allow-private-ips, --allow-insecure-http) \
             require building cordis-cli with `--features http-fetch`"
                .to_owned(),
        );
    }
    for deps in deps_list {
        if let Some(ref url) = deps.url {
            let trimmed = url.trim();
            if !trimmed
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
            {
                return Err(format!(
                    "remote runtime URL '{trimmed}' requires building cordis-cli with `--features http-fetch`"
                ));
            }
        }
    }
    let mirror = mirror_root.ok_or_else(|| {
        "cordis runtime fetch without --features http-fetch requires --mirror-root for file:// mirror URLs"
            .to_owned()
    })?;
    Ok(Arc::new(cordis_bundle::LocalMirrorFetcher::new(mirror)))
}

#[cfg(feature = "http-fetch")]
mod http_fetch {
    use std::collections::BTreeSet;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cordis_bundle::{
        FetchError, HttpRuntimeFetcher, LocalMirrorFetcher, RuntimeDeps, RuntimeFetcher,
        RuntimeStore, UrlAccessPolicy,
    };
    use cordis_permissions::{
        NetConnectTarget, PermissionChecker, PermissionGrant, PermissionPolicyConfig,
        PermissionPreset,
    };
    use cordis_permissions_contract::PermissionEntitlements;

    pub(super) fn build_http_fetcher(
        store_path: &Path,
        deps_list: &[&RuntimeDeps],
        mirror_root: Option<PathBuf>,
        allowed_hosts: Vec<String>,
        allow_private_ips: bool,
        allow_insecure_http: bool,
    ) -> Result<Arc<dyn RuntimeFetcher>, String> {
        for raw in &allowed_hosts {
            if cordis_permissions::parse_host_rule(raw).is_none() {
                return Err(format!(
                    "invalid --allow-host rule '{raw}': expected host, host:port, [ipv6], or [ipv6]:port (no schemes, wildcards, userinfo, or port 0)"
                ));
            }
        }

        if allowed_hosts.is_empty() {
            let store = RuntimeStore::new(store_path);
            for deps in deps_list {
                let is_remote = deps.url.as_deref().is_some_and(|u| {
                    let trimmed = u.trim();
                    trimmed
                        .get(..7)
                        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
                        || trimmed
                            .get(..8)
                            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
                });
                let cached = store
                    .runtime_dir(&deps.abi_hash, &deps.bundle_sha256)
                    .is_dir();
                if is_remote && !cached {
                    return Err(format!(
                        "remote runtime URL '{}' requires explicit --allow-host <pattern> (automatic trust of bundle runtime_deps.url is disabled)",
                        deps.url.as_deref().unwrap_or_default().trim()
                    ));
                }
            }
        }

        let policy =
            PermissionUrlPolicy::new(&allowed_hosts, allow_private_ips, allow_insecure_http)?;
        let mut fetcher =
            HttpRuntimeFetcher::new(Arc::new(policy)).allow_insecure_http(allow_insecure_http);
        if let Some(mirror) = mirror_root {
            fetcher = fetcher.with_local_mirror(LocalMirrorFetcher::new(mirror));
        }
        Ok(Arc::new(fetcher))
    }

    /// [`UrlAccessPolicy`] adapter backed by [`PermissionChecker::check_net_connect`].
    struct PermissionUrlPolicy {
        checker: PermissionChecker,
    }

    impl PermissionUrlPolicy {
        fn new(
            allowed_hosts: &[String],
            allow_private_ips: bool,
            allow_insecure_http: bool,
        ) -> Result<Self, String> {
            let host_set: BTreeSet<String> = allowed_hosts.iter().cloned().collect();
            let entitlements = PermissionEntitlements::default();
            let mut deny = BTreeSet::new();
            if !allow_insecure_http {
                deny.insert("net:http".to_owned());
            }
            let policy = PermissionPolicyConfig {
                preset: PermissionPreset::Standard,
                allow_hosts: host_set,
                allow_private_net: allow_private_ips,
                deny,
                ..PermissionPolicyConfig::default()
            };
            let grant =
                PermissionGrant::compile("cordis.cli.runtime", &entitlements, None, &policy, None)
                    .map_err(|e| {
                        format!("failed to compile runtime fetch permission policy: {e}")
                    })?;
            Ok(Self {
                checker: PermissionChecker::new(grant),
            })
        }
    }

    impl UrlAccessPolicy for PermissionUrlPolicy {
        fn check_connect(
            &self,
            host: &str,
            port: u16,
            is_https: bool,
            addrs: &[SocketAddr],
        ) -> Result<(), FetchError> {
            if addrs.is_empty() {
                return Err(FetchError::Denied {
                    url: format!("{host}:{port}"),
                    reason: "DNS resolution returned no addresses".to_owned(),
                });
            }
            for addr in addrs {
                let target = NetConnectTarget::new(host)
                    .with_port(port)
                    .with_resolved_ip(addr.ip())
                    .with_https(is_https);
                self.checker
                    .check_net_connect(target)
                    .map_err(|e| FetchError::Denied {
                        url: format!("{host}:{port}"),
                        reason: e.to_string(),
                    })?;
            }
            Ok(())
        }
    }
}
