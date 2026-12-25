//! CLI subcommand modules and shared argument, manifest, and confined-locale helpers.

pub mod build;
pub mod inspect;
pub mod new;
pub mod perms;
pub mod runtime;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use cordis_bundle::{
    BundleManifest, MAX_BUNDLE_MANIFEST_BYTES, SafeRelPath, safe_fs, validate_semver_version,
};
use cordis_permissions_contract::{
    LocalizedText, PermissionEntitlements, validate_plugin_id, validate_relative_locales_path,
};
use serde::{Deserialize, Serialize};

/// Standalone `cordis.plugin.json` source manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifestFile {
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// Plugin SemVer version.
    #[serde(default = "default_version")]
    pub version: String,
    /// Optional confined relative locales directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locales: Option<SafeRelPath>,
    /// Declarative sandbox permissions.
    #[serde(default)]
    pub permissions: PermissionEntitlements,
}

fn default_version() -> String {
    "0.1.0".to_owned()
}

/// Unified loaded manifest input (either `cordis.plugin.json` or `cordis.bundle.json`).
pub struct LoadedInput {
    /// Core plugin metadata and permissions.
    pub manifest: PluginManifestFile,
    /// Full bundle descriptor when the input was a `cordis.bundle.json`.
    pub bundle: Option<BundleManifest>,
}

/// Splits `--flag=value` into `("--flag", Some("value"))`; leaves other arguments intact.
pub fn split_long_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--")
        && let Some((name, val)) = arg.split_once('=')
    {
        return (name, Some(val));
    }
    (arg, None)
}

/// Extracts a required option value from inline `--flag=value` or the next argument,
/// rejecting missing or `-`-prefixed values.
pub fn take_opt_value(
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

/// Parses a single positional path argument plus optional `--locale` / `-l` flag.
/// Returns `Ok(None)` when `-h` / `--help` was requested.
pub fn parse_single_path_and_locale(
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

/// Validates a standalone `cordis.plugin.json` manifest fail-closed.
pub fn validate_plugin_manifest(manifest: &PluginManifestFile) -> Result<(), String> {
    validate_semver_version(&manifest.version).map_err(|e| e.to_string())?;
    validate_plugin_id(&manifest.plugin_id)
        .map_err(|e| format!("invalid plugin_id '{}': {e}", manifest.plugin_id))?;
    manifest
        .permissions
        .validate(&manifest.plugin_id)
        .map_err(|e| format!("invalid permissions manifest: {e}"))?;
    if let Some(ref locales) = manifest.locales {
        validate_relative_locales_path(locales.as_str())
            .map_err(|e| format!("invalid locales path: {e}"))?;
    }
    Ok(())
}

/// Loads a `cordis.plugin.json` using `safe_fs` (`O_NOFOLLOW` + bounded read).
pub fn load_manifest(path: &Path) -> Result<PluginManifestFile, String> {
    let bytes = safe_fs::read_regular_file_bounded_nofollow(path, MAX_BUNDLE_MANIFEST_BYTES)
        .map_err(|e| format!("failed to read manifest '{}': {e}", path.display()))?;
    let raw = String::from_utf8(bytes)
        .map_err(|e| format!("manifest '{}' is not valid UTF-8: {e}", path.display()))?;
    serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse manifest '{}': {e}", path.display()))
}

/// Loads and validates either a `cordis.bundle.json` or a `cordis.plugin.json`
/// via `safe_fs` (`O_NOFOLLOW` + bounded read).
pub fn load_manifest_or_bundle(path: &Path) -> Result<LoadedInput, String> {
    let bytes = safe_fs::read_regular_file_bounded_nofollow(path, MAX_BUNDLE_MANIFEST_BYTES)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let raw = String::from_utf8(bytes)
        .map_err(|e| format!("'{}' is not valid UTF-8: {e}", path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse JSON '{}': {e}", path.display()))?;

    if val.get("bundle_schema").is_some() {
        let bundle: BundleManifest = serde_json::from_value(val)
            .map_err(|e| format!("failed to parse bundle '{}': {e}", path.display()))?;
        bundle.validate().map_err(|e| e.to_string())?;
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

/// Strips POSIX `.UTF-8` codeset and `@modifier` suffixes from a locale tag.
pub fn strip_posix_locale_suffix(locale: &str) -> &str {
    let trimmed = locale.trim();
    let without_modifier = trimmed.split_once('@').map_or(trimmed, |(head, _)| head);
    let without_codeset = without_modifier
        .split_once('.')
        .map_or(without_modifier, |(head, _)| head);
    without_codeset.trim()
}

/// Builds a prioritized BCP 47 fallback tag list (`zh-hant-tw` -> `zh-hant` -> `zh` -> `default` -> `en`).
pub fn bcp47_fallback_candidates(locale: &str) -> Vec<String> {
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

/// Loads and merges confined locale catalog JSON files via `cordis_bundle::safe_fs`.
pub fn load_locale_catalog(
    manifest_path: &Path,
    locales_dir: Option<&SafeRelPath>,
    locale: &str,
) -> BTreeMap<String, String> {
    let Some(rel_locales) = locales_dir else {
        return BTreeMap::new();
    };
    let parent = match manifest_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let Ok((canon_locales_dir, _dir_fd)) = safe_fs::open_confined_dir(parent, rel_locales) else {
        return BTreeMap::new();
    };

    let Ok(entries) = fs::read_dir(&canon_locales_dir) else {
        return BTreeMap::new();
    };
    let mut file_names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    file_names.sort();

    let mut available: BTreeMap<String, SafeRelPath> = BTreeMap::new();
    for name in file_names {
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let Ok(rel_file) = SafeRelPath::parse_single_filename(&name) else {
            continue;
        };
        let norm_stem = stem.trim().replace('_', "-").to_ascii_lowercase();
        available.entry(norm_stem).or_insert(rel_file);
    }

    let mut merged = BTreeMap::new();
    for tag in bcp47_fallback_candidates(locale).into_iter().rev() {
        let Some(rel_file) = available.get(&tag) else {
            continue;
        };
        let Ok(bytes) =
            safe_fs::read_confined_file_bounded(&canon_locales_dir, rel_file, MAX_BUNDLE_MANIFEST_BYTES)
        else {
            continue;
        };
        if let Ok(map) = serde_json::from_slice::<BTreeMap<String, String>>(&bytes) {
            merged.extend(map.into_iter().map(|(k, v)| {
                (
                    k,
                    cordis_permissions_contract::sanitize_localized_display(&v),
                )
            }));
        }
    }
    merged
}

/// Resolves a [`LocalizedText`] value against an external `$key` locale catalog,
/// applying terminal display sanitization on catalog hits as defense-in-depth.
pub fn resolve_with_catalog(
    text: &LocalizedText,
    locale: &str,
    catalog: &BTreeMap<String, String>,
) -> String {
    let resolved = text.resolve(strip_posix_locale_suffix(locale));
    if let Some(key) = resolved.strip_prefix('$')
        && let Some(val) = catalog.get(key)
    {
        return cordis_permissions_contract::sanitize_localized_display(val);
    }
    resolved
}

fn is_rust_keyword_2024(name: &str) -> bool {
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

fn is_windows_reserved_pkg_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// Derives a valid Cargo `[package].name` and `[lib].name` pair from any valid
/// canonical `plugin_id` (shared by `cordis new` and `cordis build`).
pub fn derive_rust_pkg_and_crate_name(plugin_id: &str) -> (String, String) {
    let base = plugin_id.replace('.', "-");
    let crate_cand = base.replace('-', "_");
    let starts_with_digit = base.as_bytes().first().is_some_and(u8::is_ascii_digit);
    if base.is_empty()
        || starts_with_digit
        || is_rust_keyword_2024(&crate_cand)
        || is_windows_reserved_pkg_name(&base)
    {
        (format!("cordis-{base}"), format!("cordis_{crate_cand}"))
    } else {
        (base, crate_cand)
    }
}

/// Sets explicit Unix permission bits on a staged `NamedTempFile` before atomic persist.
#[cfg(unix)]
pub fn set_temp_file_mode(
    tmp: &tempfile::NamedTempFile,
    mode: u32,
    dest: &Path,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|e| format!("failed to set permissions on '{}': {e}", dest.display()))
}

/// No-op permission setter on non-Unix platforms.
#[cfg(not(unix))]
pub fn set_temp_file_mode(
    _tmp: &tempfile::NamedTempFile,
    _mode: u32,
    _dest: &Path,
) -> Result<(), String> {
    Ok(())
}

/// Writes UTF-8 content to `path` with a contextual error message.
pub fn write_file(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|e| format!("failed to write '{}': {e}", path.display()))
}
