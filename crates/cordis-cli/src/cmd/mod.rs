//! CLI subcommand modules and shared argument, manifest, and confined-locale helpers.

pub mod build;
pub mod inspect;
pub mod new;
pub mod perms;
pub mod runtime;

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use cordis_bundle::{
    BundleManifest, MAX_BUNDLE_MANIFEST_BYTES, SafeRelPath, safe_fs, validate_semver_version,
};
use cordis_permissions_contract::{
    LocalizedText, PermissionEntitlements, is_symlink_or_reparse, validate_plugin_id,
    validate_relative_locales_path,
};
use serde::{Deserialize, Serialize};

/// Standalone `cordis.plugin.json` source manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifestFile {
    /// Canonical plugin ID.
    pub plugin_id: String,
    /// Plugin SemVer version (required).
    pub version: String,
    /// Optional confined relative locales directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locales: Option<SafeRelPath>,
    /// Declarative sandbox permissions.
    #[serde(default)]
    pub permissions: PermissionEntitlements,
}

/// Strongly-typed loaded manifest input (`cordis.plugin.json` or `cordis.bundle.json`).
pub enum LoadedManifestInput {
    /// Standalone source manifest (`cordis.plugin.json`).
    Source(PluginManifestFile),
    /// Packaged bundle manifest (`cordis.bundle.json`).
    Bundle(BundleManifest),
}

impl LoadedManifestInput {
    /// Returns the canonical plugin ID.
    pub fn plugin_id(&self) -> &str {
        match self {
            Self::Source(m) => &m.plugin_id,
            Self::Bundle(b) => &b.plugin_id,
        }
    }

    /// Returns the plugin SemVer version string.
    pub fn version(&self) -> &str {
        match self {
            Self::Source(m) => &m.version,
            Self::Bundle(b) => &b.version,
        }
    }

    /// Returns the optional confined relative locales path.
    pub fn locales(&self) -> Option<&SafeRelPath> {
        match self {
            Self::Source(m) => m.locales.as_ref(),
            Self::Bundle(b) => b.locales.as_ref(),
        }
    }

    /// Returns the declarative permission entitlements.
    pub fn permissions(&self) -> &PermissionEntitlements {
        match self {
            Self::Source(m) => &m.permissions,
            Self::Bundle(b) => &b.permissions,
        }
    }

    /// Returns the underlying bundle manifest when the input was a `cordis.bundle.json`.
    pub fn as_bundle(&self) -> Option<&BundleManifest> {
        match self {
            Self::Source(_) => None,
            Self::Bundle(b) => Some(b),
        }
    }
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

/// Probes whether `path` exists as a regular file without following symlinks.
/// Returns `Ok(false)` on `NotFound`, `Err` on symlink/reparse point or I/O error.
pub fn probe_regular_file_nofollow(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(format!(
                    "refusing symlink or reparse point '{}'",
                    path.display()
                ));
            }
            Ok(meta.is_file())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("failed to stat '{}': {err}", path.display())),
    }
}

/// Loads a `cordis.plugin.json` using `safe_fs` (`O_NOFOLLOW` + bounded UTF-8 read)
/// and validates it fail-closed.
fn parse_plugin_manifest_value(
    path: &Path,
    val: serde_json::Value,
) -> Result<PluginManifestFile, String> {
    if val
        .as_object()
        .is_some_and(|obj| !obj.contains_key("version"))
    {
        return Err(format!(
            "manifest '{}' is missing required 'version' field (expected SemVer string, e.g. \"0.1.0\")",
            path.display()
        ));
    }
    let manifest: PluginManifestFile = serde_json::from_value(val)
        .map_err(|e| format!("failed to parse manifest '{}': {e}", path.display()))?;
    validate_plugin_manifest(&manifest)?;
    Ok(manifest)
}

pub fn load_manifest(path: &Path) -> Result<PluginManifestFile, String> {
    let raw = safe_fs::read_regular_file_utf8_bounded(
        path,
        MAX_BUNDLE_MANIFEST_BYTES,
        safe_fs::SymlinkPolicy::NoFollow,
    )
    .map_err(|e| format!("failed to read manifest '{}': {e}", path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse manifest '{}': {e}", path.display()))?;
    parse_plugin_manifest_value(path, val)
}

/// Loads and validates a `cordis.bundle.json` using `safe_fs` (`O_NOFOLLOW` + bounded UTF-8 read).
/// Rejects standalone `cordis.plugin.json` source manifests fail-closed.
pub fn load_bundle(path: &Path) -> Result<BundleManifest, String> {
    let raw = safe_fs::read_regular_file_utf8_bounded(
        path,
        MAX_BUNDLE_MANIFEST_BYTES,
        safe_fs::SymlinkPolicy::NoFollow,
    )
    .map_err(|e| format!("failed to read bundle '{}': {e}", path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse JSON '{}': {e}", path.display()))?;
    if val.get("bundle_schema").is_none() {
        return Err(format!(
            "'{}' is a cordis.plugin.json, not a cordis.bundle.json",
            path.display()
        ));
    }
    let bundle: BundleManifest = serde_json::from_value(val)
        .map_err(|e| format!("failed to parse bundle '{}': {e}", path.display()))?;
    bundle.validate().map_err(|e| e.to_string())?;
    Ok(bundle)
}

/// Loads and validates either a `cordis.bundle.json` or a `cordis.plugin.json`
/// via `safe_fs` (`O_NOFOLLOW` + bounded UTF-8 read) in a single JSON parse pass.
pub fn load_manifest_or_bundle(path: &Path) -> Result<LoadedManifestInput, String> {
    let raw = safe_fs::read_regular_file_utf8_bounded(
        path,
        MAX_BUNDLE_MANIFEST_BYTES,
        safe_fs::SymlinkPolicy::NoFollow,
    )
    .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse JSON '{}': {e}", path.display()))?;

    if val.get("bundle_schema").is_some() {
        let bundle: BundleManifest = serde_json::from_value(val)
            .map_err(|e| format!("failed to parse bundle '{}': {e}", path.display()))?;
        bundle.validate().map_err(|e| e.to_string())?;
        Ok(LoadedManifestInput::Bundle(bundle))
    } else {
        Ok(LoadedManifestInput::Source(parse_plugin_manifest_value(
            path, val,
        )?))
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
    if !norm.is_empty() && norm.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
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
/// Fails closed on symlinks (e.g. `locales -> .`), invalid filenames, I/O errors, or
/// malformed JSON. Only a missing locales directory (`NotFound`) yields an empty catalog.
pub fn load_locale_catalog(
    manifest_path: &Path,
    locales_dir: Option<&SafeRelPath>,
    locale: &str,
) -> Result<BTreeMap<String, String>, String> {
    let Some(rel_locales) = locales_dir else {
        return Ok(BTreeMap::new());
    };
    let parent = match manifest_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let root_dir = safe_fs::ConfinedDir::open_root(parent)
        .map_err(|e| format!("unsafe manifest directory '{}': {e}", parent.display()))?;
    let locales_confined = match root_dir.open_subdir(rel_locales) {
        Ok(dir) => dir,
        Err(safe_fs::SafeFsError::Io { ref source, .. })
            if source.kind() == ErrorKind::NotFound =>
        {
            return Ok(BTreeMap::new());
        }
        Err(e) => {
            return Err(format!(
                "unsafe locales directory '{}': {e}",
                rel_locales.as_str()
            ));
        }
    };
    let file_names = locales_confined.read_entry_names().map_err(|e| {
        format!(
            "failed to read locales directory '{}': {e}",
            locales_confined.root().display()
        )
    })?;

    let mut available: BTreeMap<String, SafeRelPath> = BTreeMap::new();
    for name in file_names {
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let rel_file = SafeRelPath::parse_single_filename(&name).map_err(|e| {
            format!(
                "invalid locale filename '{name}' in '{}': {e}",
                rel_locales.as_str()
            )
        })?;
        let norm_stem = stem.trim().replace('_', "-").to_ascii_lowercase();
        available.entry(norm_stem).or_insert(rel_file);
    }

    let mut merged = BTreeMap::new();
    for tag in bcp47_fallback_candidates(locale).into_iter().rev() {
        let Some(rel_file) = available.get(&tag) else {
            continue;
        };
        let bytes = locales_confined
            .read_file_bounded(rel_file, MAX_BUNDLE_MANIFEST_BYTES)
            .map_err(|e| {
                format!(
                    "failed to read locale catalog '{}/{}': {e}",
                    rel_locales.as_str(),
                    rel_file.as_str()
                )
            })?;
        let map: BTreeMap<String, String> = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "failed to parse locale catalog '{}/{}': {e}",
                rel_locales.as_str(),
                rel_file.as_str()
            )
        })?;
        merged.extend(map.into_iter().map(|(k, v)| {
            (
                k,
                cordis_permissions_contract::sanitize_localized_display(&v),
            )
        }));
    }
    Ok(merged)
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

/// Resolves the default shared native runtime store root using `var_os`
/// (`$CORDIS_RUNTIME_STORE`, `$HOME/.cordis/runtime-store`, or Windows `%USERPROFILE%`).
pub fn default_runtime_store_root() -> PathBuf {
    if let Some(env_dir) = std::env::var_os("CORDIS_RUNTIME_STORE")
        && !env_dir.is_empty()
    {
        return PathBuf::from(env_dir);
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".cordis").join("runtime-store");
    }
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE")
        && !profile.is_empty()
    {
        return PathBuf::from(profile).join(".cordis").join("runtime-store");
    }
    PathBuf::from(".cordis-runtime-store")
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

/// Atomically writes UTF-8 content to `path` via `safe_fs::write_file_atomic` (`0o644`).
pub fn write_file(path: &Path, content: &str) -> Result<(), String> {
    safe_fs::write_file_atomic(path, content.as_bytes(), 0o644)
        .map_err(|e| format!("failed to write '{}': {e}", path.display()))
}

#[cfg(test)]
mod tests;
