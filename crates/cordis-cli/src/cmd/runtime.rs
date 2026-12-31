//! `cordis runtime` — manage the shared native runtime store (`gc`, `fetch`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis_bundle::{RuntimeDeps, RuntimeFetcher, RuntimeStore};

use crate::cmd::{load_manifest_or_bundle, split_long_flag, take_opt_value};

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
        --manifests-dir <dir>    Directory containing installed cordis.bundle.json files
        --bundle <path>          Explicit referenced cordis.bundle.json path (repeatable)
        --json                   Emit machine-readable JSON GcReport

OPTIONS (fetch):
    <bundle.json>                Path to cordis.bundle.json declaring runtime_deps
        --store <dir>            Runtime store root
        --mirror-root <dir>      Confined local directory root for file:// mirror URLs
        --allow-host <pattern>   Explicitly allowlisted host pattern (repeatable)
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

fn default_store_root() -> PathBuf {
    if let Ok(env_dir) = std::env::var("CORDIS_RUNTIME_STORE")
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir);
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".cordis").join("runtime-store");
    }
    PathBuf::from(".cordis-runtime-store")
}

fn run_gc(args: &[String]) -> Result<(), String> {
    let mut store_root: Option<PathBuf> = None;
    let mut manifests_dirs: Vec<PathBuf> = Vec::new();
    let mut bundle_paths: Vec<PathBuf> = Vec::new();
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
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
            "--json" if inline.is_none() => {
                json_output = true;
            }
            other => return Err(format!("unknown option '{other}' for cordis runtime gc")),
        }
        i += 1;
    }

    for dir in &manifests_dirs {
        collect_bundle_files(dir, &mut bundle_paths)?;
    }

    let mut referenced = HashSet::new();
    for path in &bundle_paths {
        let loaded = load_manifest_or_bundle(path)?;
        if let Some(bundle) = loaded.bundle {
            for art in &bundle.artifacts {
                if let Some(ref deps) = art.runtime_deps {
                    referenced.insert(format!("{}/{}", deps.abi_hash, deps.bundle_sha256.as_hex()));
                }
            }
        }
    }

    let store = RuntimeStore::new(store_root.unwrap_or_else(default_store_root));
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
    if !dir.exists() {
        return Err(format!(
            "manifests directory '{}' does not exist (refusing to GC with incomplete reference set)",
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
        if path.is_dir() {
            let candidate = path.join("cordis.bundle.json");
            if candidate.is_file() {
                out.push(candidate);
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some("cordis.bundle.json") {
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
    let loaded = load_manifest_or_bundle(&bundle_path)?;
    let bundle = loaded.bundle.ok_or_else(|| {
        format!(
            "'{}' is a cordis.plugin.json, not a cordis.bundle.json",
            bundle_path.display()
        )
    })?;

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

    let fetcher = build_runtime_fetcher(
        &deps_list,
        mirror_root,
        allowed_hosts,
        allow_private_ips,
        allow_insecure_http,
    )?;

    let store =
        RuntimeStore::new(store_root.unwrap_or_else(default_store_root)).with_fetcher(fetcher);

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
    deps_list: &[&RuntimeDeps],
    mirror_root: Option<PathBuf>,
    allowed_hosts: Vec<String>,
    allow_private_ips: bool,
    allow_insecure_http: bool,
) -> Result<Arc<dyn RuntimeFetcher>, String> {
    http_fetch::build_http_fetcher(
        deps_list,
        mirror_root,
        allowed_hosts,
        allow_private_ips,
        allow_insecure_http,
    )
}

#[cfg(not(feature = "http-fetch"))]
fn build_runtime_fetcher(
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
    use std::path::PathBuf;
    use std::sync::Arc;

    use cordis_bundle::{
        FetchError, HttpRuntimeFetcher, LocalMirrorFetcher, RuntimeDeps, RuntimeFetcher,
        UrlAccessPolicy,
    };
    use cordis_permissions::{
        NetConnectTarget, PermissionChecker, PermissionGrant, PermissionPolicyConfig,
        PermissionPreset,
    };
    use cordis_permissions_contract::PermissionEntitlements;

    pub(super) fn build_http_fetcher(
        deps_list: &[&RuntimeDeps],
        mirror_root: Option<PathBuf>,
        mut allowed_hosts: Vec<String>,
        allow_private_ips: bool,
        allow_insecure_http: bool,
    ) -> Result<Arc<dyn RuntimeFetcher>, String> {
        if allowed_hosts.is_empty() {
            for deps in deps_list {
                if let Some(ref url) = deps.url
                    && let Some(host_port) = extract_url_host_port(url)?
                {
                    allowed_hosts.push(host_port);
                }
            }
        } else {
            for raw in &allowed_hosts {
                if cordis_permissions::parse_host_rule(raw).is_none() {
                    return Err(format!(
                        "invalid --allow-host rule '{raw}': expected host, host:port, [ipv6], or [ipv6]:port (no schemes, wildcards, userinfo, or port 0)"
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
            let grant = PermissionGrant::compile(
                "cordis.cli.runtime",
                &entitlements,
                None,
                &policy,
                None,
            )
            .map_err(|e| format!("failed to compile runtime fetch permission policy: {e}"))?;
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

    /// Extracts a canonical `host:port` or `[ipv6]:port` allowlist rule from an
    /// `http://` or `https://` runtime URL, pinning the effective port (defaulting
    /// to 80/443). Returns `Ok(None)` for `file://` mirror URLs so outbound network
    /// stays deny-all. Fails closed on malformed URLs or `userinfo@host`.
    fn extract_url_host_port(url: &str) -> Result<Option<String>, String> {
        let trimmed = url.trim();
        if trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
        {
            return Ok(None);
        }
        let (rest, default_port) = if trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        {
            (&trimmed[8..], 443u16)
        } else if trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        {
            (&trimmed[7..], 80u16)
        } else {
            return Err(format!("unsupported runtime URL scheme in '{trimmed}'"));
        };

        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.is_empty() || authority.contains('@') {
            return Err(format!(
                "invalid runtime URL authority in '{trimmed}' (empty or contains userinfo)"
            ));
        }

        let (host, parsed_port) = cordis_permissions::parse_host_rule(authority)
            .ok_or_else(|| format!("invalid runtime URL host/port in '{trimmed}'"))?;
        let effective_port = parsed_port.unwrap_or(default_port);
        let canonical = if host.contains(':') {
            format!("[{host}]:{effective_port}")
        } else {
            format!("{host}:{effective_port}")
        };
        Ok(Some(canonical))
    }
}
