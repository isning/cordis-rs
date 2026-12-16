//! Pure, zero-engine permission contract types and validators for Cordis plugins.
//!
//! This crate sits at Level 0 of the workspace dependency graph:
//! - Zero internal crate dependencies.
//! - Zero runtime permission-engine dependencies.
//! - Optional `serde` support (`default = []`) so proc-macros (`cordis-plugin-macros`)
//!   and lightweight targets can depend on canonical validators without pulling in `serde`.

#![warn(missing_docs)]

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

/// Current schema version for [`PermissionEntitlements`].
pub const PERMISSIONS_SCHEMA_VERSION: u32 = 1;

/// Maximum Unicode scalar value length retained after sanitizing a localized
/// permission display string.
pub const MAX_LOCALIZED_TEXT_CHARS: usize = 256;

/// Built-in permission namespaces reserved by the Cordis host and WASI runtime.
///
/// Custom plugin permissions (`<namespace>:<action>`) are rejected if their
/// namespace matches any of these prefixes exactly or starts with `<prefix>.`.
pub const RESERVED_PERMISSION_NAMESPACES: [&str; 9] = [
    "cordis", "fs", "net", "env", "sys", "wasi", "service", "event", "js",
];

#[cfg(feature = "serde")]
const fn default_schema_version() -> u32 {
    PERMISSIONS_SCHEMA_VERSION
}

/// Validates a canonical plugin identifier (e.g. `org.example.weather`).
///
/// Rules:
/// - Length `1..=64` ASCII bytes.
/// - Allowed characters: `[a-z0-9._-]`.
/// - Must start with `[a-z0-9]` and must not end with `.` or `-`.
/// - Must not contain `..`.
pub fn validate_plugin_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() || id.len() > 64 {
        return Err("plugin id must be 1..=64 ASCII characters");
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err("plugin id must start with [a-z0-9]");
    }
    if matches!(bytes[bytes.len() - 1], b'.' | b'-') {
        return Err("plugin id must not end with '.' or '-'");
    }
    if id.contains("..") {
        return Err("plugin id must not contain '..'");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("plugin id may only contain [a-z0-9._-]");
    }
    Ok(())
}

/// Returns `true` if `namespace` is one of the 9 reserved Cordis/WASI
/// permission namespaces (`cordis`, `fs`, `net`, `env`, `sys`, `wasi`,
/// `service`, `event`, `js`) or a sub-namespace (`<reserved>.*`).
pub fn is_reserved_permission_namespace(namespace: &str) -> bool {
    RESERVED_PERMISSION_NAMESPACES.iter().any(|&reserved| {
        namespace == reserved
            || namespace
                .strip_prefix(reserved)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// Validates a custom plugin-defined permission identifier (`<namespace>:<action>`).
///
/// Rules:
/// - Exactly one `:` separating `<namespace>` and `<action>`.
/// - Both `<namespace>` and `<action>` satisfy [`validate_plugin_id`].
/// - `<namespace>` must not collide with any of the 9 reserved namespaces
///   (`cordis`, `fs`, `net`, `env`, `sys`, `wasi`, `service`, `event`, `js`)
///   or `<reserved>.*`.
pub fn validate_custom_permission_id(id: &str) -> Result<(), &'static str> {
    let Some((namespace, action)) = id.split_once(':') else {
        return Err("custom permission id must have the form `<namespace>:<action>`");
    };
    if action.contains(':') {
        return Err("custom permission id must contain exactly one ':'");
    }
    validate_plugin_id(namespace).map_err(|_| "invalid custom permission namespace")?;
    validate_plugin_id(action).map_err(|_| "invalid custom permission action")?;
    if is_reserved_permission_namespace(namespace) {
        return Err(
            "custom permission namespace is reserved (cordis, fs, net, env, sys, wasi, service, event, js)",
        );
    }
    Ok(())
}

/// Validates a relative locales directory/file path declared in plugin metadata
/// or `#[cordis_plugin(locales = "...")]`.
///
/// Rejects empty paths, leading `/` or `\`, parent traversal (`..`),
/// backslashes, colons (Windows drive letters / ADS), NUL bytes, and control
/// characters.
pub fn validate_relative_locales_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("locales path must not be empty");
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return Err("locales path must be relative");
    }
    if path.contains('\\') {
        return Err("locales path must use '/' separators and must not contain '\\'");
    }
    if path.contains(':') {
        return Err("locales path must not contain ':'");
    }
    if path.contains('\0') || path.chars().any(|c| c.is_control()) {
        return Err("locales path must not contain NUL or control characters");
    }
    for segment in path.split('/') {
        if segment == ".." {
            return Err("locales path must not contain '..' traversal segments");
        }
    }
    Ok(())
}

/// Sanitizes localized text before rendering in CLI/UI permission prompts.
///
/// - Strips ANSI CSI (`ESC [ ...`) and OSC (`ESC ] ...`) escape sequences.
/// - Strips Unicode Bidi override/isolate controls and zero-width characters.
/// - Collapses `\n`, `\r`, `\t` into single ASCII spaces and drops remaining
///   control characters.
/// - Truncates to [`MAX_LOCALIZED_TEXT_CHARS`] scalar values and trims edges.
pub fn sanitize_localized_display(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_LOCALIZED_TEXT_CHARS));
    let mut chars = raw.chars().peekable();
    let mut char_count = 0usize;
    let mut last_was_space = false;

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ ... <final byte 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC sequence: ESC ] ... (BEL or ST = ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }

        // Strip Bidi controls, zero-width characters, and BOM.
        if matches!(
            c,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        ) {
            continue;
        }

        if matches!(c, '\n' | '\r' | '\t') {
            if !last_was_space && !out.is_empty() && char_count < MAX_LOCALIZED_TEXT_CHARS {
                out.push(' ');
                char_count += 1;
                last_was_space = true;
            }
            continue;
        }

        if c.is_control() {
            continue;
        }

        if char_count >= MAX_LOCALIZED_TEXT_CHARS {
            break;
        }

        if c == ' ' {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                char_count += 1;
                last_was_space = true;
            }
        } else {
            out.push(c);
            char_count += 1;
            last_was_space = false;
        }
    }

    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Typed permission identifier (built-in such as `net:https`, `fs:read`,
/// `sys:exec:/usr/bin/git`, or custom `<namespace>:<action>`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct PermissionId(String);

impl PermissionId {
    /// Constructs a validated [`PermissionId`], rejecting empty strings, NUL
    /// bytes, and control characters.
    pub fn new(raw: impl Into<String>) -> Result<Self, &'static str> {
        let s = raw.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("permission id must not be empty");
        }
        if trimmed.contains('\0') || trimmed.chars().any(|c| c.is_control()) {
            return Err("permission id must not contain NUL or control characters");
        }
        if trimmed.len() == s.len() {
            Ok(Self(s))
        } else {
            Ok(Self(trimmed.to_owned()))
        }
    }

    /// Returns the permission identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the wrapper and returns the inner `String`.
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for PermissionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for PermissionId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PermissionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PermissionId {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

/// Strongly typed filesystem access mode used in policy rules and runtime checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum FsAccessMode {
    /// Read-only filesystem access (`fs:read`).
    Read,
    /// Read-write filesystem access (`fs:write`).
    Write,
}

impl FsAccessMode {
    /// Returns the canonical permission ID corresponding to this access mode.
    pub const fn permission_id(self) -> &'static str {
        match self {
            Self::Read => "fs:read",
            Self::Write => "fs:write",
        }
    }

    /// Returns `true` when this mode grants or requests write access.
    pub const fn is_write(self) -> bool {
        matches!(self, Self::Write)
    }
}

/// Strongly typed filesystem scope rule pairing an [`FsAccessMode`] with a
/// host filesystem root [`PathBuf`].
///
/// Replaces ad-hoc `"fs:read:<path>"` / `"fs:write:<path>"` string prefix
/// encoding so non-UTF-8 OS paths and access modes never lose fidelity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FsScopeRule {
    /// Granted access mode (`Read` or `Write`).
    pub mode: FsAccessMode,
    /// Root filesystem path governed by this rule.
    pub path: PathBuf,
}

impl FsScopeRule {
    /// Constructs a new [`FsScopeRule`] with the given access mode and path.
    pub fn new(mode: FsAccessMode, path: impl Into<PathBuf>) -> Self {
        Self {
            mode,
            path: path.into(),
        }
    }

    /// Convenience constructor for a read-only [`FsScopeRule`].
    pub fn read(path: impl Into<PathBuf>) -> Self {
        Self::new(FsAccessMode::Read, path)
    }

    /// Convenience constructor for a read-write [`FsScopeRule`].
    pub fn write(path: impl Into<PathBuf>) -> Self {
        Self::new(FsAccessMode::Write, path)
    }
}

/// Scoped per-plugin container directory category.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ContainerDirKind {
    /// Persistent plugin data directory (`data/`).
    Data = 0,
    /// Recomputable cache directory (`cache/`).
    Cache = 1,
    /// Ephemeral temporary directory (`tmp/`).
    Tmp = 2,
}

impl ContainerDirKind {
    /// Returns the lowercase canonical name (`"data"`, `"cache"`, `"tmp"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Cache => "cache",
            Self::Tmp => "tmp",
        }
    }
}

/// Scoped container directories always owned by a plugin instance.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ContainerDirs {
    /// Persistent plugin data directory.
    pub data_dir: PathBuf,
    /// Recomputable cache directory.
    pub cache_dir: PathBuf,
    /// Ephemeral temporary directory.
    pub tmp_dir: PathBuf,
}

impl ContainerDirs {
    /// Constructs a [`ContainerDirs`] bundle from explicit paths.
    pub fn new(
        data_dir: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
        tmp_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            data_dir: data_dir.into(),
            cache_dir: cache_dir.into(),
            tmp_dir: tmp_dir.into(),
        }
    }

    /// Returns the path corresponding to `kind`.
    pub fn get(&self, kind: ContainerDirKind) -> &Path {
        match kind {
            ContainerDirKind::Data => &self.data_dir,
            ContainerDirKind::Cache => &self.cache_dir,
            ContainerDirKind::Tmp => &self.tmp_dir,
        }
    }
}

/// Host-injected permission predicate allowing a service provider to verify
/// whether the current caller plugin holds a specific custom permission.
pub trait CallerPermissionCheck: Send + Sync {
    /// Returns `true` if `caller_plugin_id` currently holds `permission_id`.
    fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool;
}

/// Localized display text supporting either a plain fallback string or a
/// BCP 47 language-tag map (e.g. `{"en": "...", "zh-CN": "..."}`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(untagged))]
pub enum LocalizedText {
    /// Single unlocalized fallback string.
    Plain(String),
    /// Map of BCP 47 locale tag to localized string.
    Map(BTreeMap<String, String>),
}

impl Default for LocalizedText {
    fn default() -> Self {
        Self::Plain(String::new())
    }
}

impl LocalizedText {
    /// Resolves the best-matching localized string for `locale` (case-insensitive
    /// exact BCP 47 match -> language prefix match -> `"en"` -> first entry) and
    /// sanitizes it with [`sanitize_localized_display`].
    pub fn resolve(&self, locale: &str) -> String {
        match self {
            Self::Plain(s) => sanitize_localized_display(s),
            Self::Map(map) => {
                if map.is_empty() {
                    return String::new();
                }
                let req_norm = locale.trim().replace('_', "-").to_ascii_lowercase();
                if !req_norm.is_empty() {
                    // 1. Exact BCP 47 match (case-insensitive).
                    if let Some((_, v)) = map.iter().find(|(k, _)| {
                        k.trim().replace('_', "-").eq_ignore_ascii_case(&req_norm)
                    }) {
                        return sanitize_localized_display(v);
                    }
                    // 2. Primary language subtag prefix match (e.g. `en-US` -> `en`).
                    let primary = req_norm.split('-').next().unwrap_or(&req_norm);
                    if let Some((_, v)) = map.iter().find(|(k, _)| {
                        let kn = k.trim().replace('_', "-").to_ascii_lowercase();
                        kn == primary || kn.split('-').next() == Some(primary)
                    }) {
                        return sanitize_localized_display(v);
                    }
                }
                // 3. Fallback to English if available.
                if let Some((_, v)) = map.iter().find(|(k, _)| {
                    let kn = k.trim().replace('_', "-").to_ascii_lowercase();
                    kn == "en" || kn.starts_with("en-")
                }) {
                    return sanitize_localized_display(v);
                }
                // 4. Deterministic first entry (BTreeMap order).
                map.values()
                    .next()
                    .map(|v| sanitize_localized_display(v))
                    .unwrap_or_default()
            }
        }
    }
}

/// Protection level of a custom permission definition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum PermissionLevel {
    /// Low-risk permission granted without elevated prompt warnings.
    #[default]
    Normal,
    /// Sensitive permission highlighted in audit prompts and lockfile diffs.
    Dangerous,
}

/// Custom permission declared by a plugin under its own namespace.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PermissionDefinition {
    /// Canonical custom permission ID (`<owner_plugin_id>:<action>`).
    pub name: String,
    /// Protection level (`Normal` vs `Dangerous`).
    #[cfg_attr(feature = "serde", serde(default))]
    pub level: PermissionLevel,
    /// Localized human-readable description shown during approval prompts.
    #[cfg_attr(feature = "serde", serde(default))]
    pub description: LocalizedText,
}

/// Tagged permission requirement declared in a plugin manifest.
///
/// Only [`PermissionRequirement::NetConnect`] carries `allow_private_ips`; all
/// other domains omit it by construction.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "domain"))]
pub enum PermissionRequirement {
    /// Read-only filesystem access (`fs.read`).
    #[cfg_attr(feature = "serde", serde(rename = "fs.read"))]
    FsRead {
        /// Scoped filesystem targets (container dir aliases or explicit paths).
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Read-write filesystem access (`fs.write`).
    #[cfg_attr(feature = "serde", serde(rename = "fs.write"))]
    FsWrite {
        /// Scoped filesystem targets (container dir aliases or explicit paths).
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Outbound network connection (`net.connect`).
    #[cfg_attr(feature = "serde", serde(rename = "net.connect"))]
    NetConnect {
        /// Exact `host:port` (or `[ipv6]:port`) targets.
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
        /// Opt-in flag allowing private/loopback/link-local IPs for outbound
        /// connections (default `false` for SSRF defense-in-depth).
        #[cfg_attr(feature = "serde", serde(default))]
        allow_private_ips: bool,
    },
    /// Inbound network bind/listen (`net.listen`).
    #[cfg_attr(feature = "serde", serde(rename = "net.listen"))]
    NetListen {
        /// Exact `host:port` (or `[ipv6]:port`) bind targets.
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Environment variable read access (`env.read`).
    #[cfg_attr(feature = "serde", serde(rename = "env.read"))]
    EnvRead {
        /// Exact environment variable names.
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Subprocess execution (`sys.exec`).
    #[cfg_attr(feature = "serde", serde(rename = "sys.exec"))]
    SysExec {
        /// Exact executable paths or names.
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
    /// Custom plugin-defined permissions (`custom`).
    #[cfg_attr(feature = "serde", serde(rename = "custom"))]
    Custom {
        /// Custom permission IDs (`<provider_plugin_id>:<action>`).
        #[cfg_attr(feature = "serde", serde(default))]
        targets: Vec<String>,
        /// Localized justification shown to operators.
        #[cfg_attr(feature = "serde", serde(default))]
        reason: LocalizedText,
    },
}

impl PermissionRequirement {
    /// Returns the wire domain name (`"fs.read"`, `"net.connect"`, etc.).
    pub const fn domain(&self) -> &'static str {
        match self {
            Self::FsRead { .. } => "fs.read",
            Self::FsWrite { .. } => "fs.write",
            Self::NetConnect { .. } => "net.connect",
            Self::NetListen { .. } => "net.listen",
            Self::EnvRead { .. } => "env.read",
            Self::SysExec { .. } => "sys.exec",
            Self::Custom { .. } => "custom",
        }
    }

    /// Returns the declared target list for this requirement.
    pub fn targets(&self) -> &[String] {
        match self {
            Self::FsRead { targets, .. }
            | Self::FsWrite { targets, .. }
            | Self::NetConnect { targets, .. }
            | Self::NetListen { targets, .. }
            | Self::EnvRead { targets, .. }
            | Self::SysExec { targets, .. }
            | Self::Custom { targets, .. } => targets,
        }
    }

    /// Returns the localized reason attached to this requirement.
    pub fn reason(&self) -> &LocalizedText {
        match self {
            Self::FsRead { reason, .. }
            | Self::FsWrite { reason, .. }
            | Self::NetConnect { reason, .. }
            | Self::NetListen { reason, .. }
            | Self::EnvRead { reason, .. }
            | Self::SysExec { reason, .. }
            | Self::Custom { reason, .. } => reason,
        }
    }

    /// Returns `true` only for [`Self::NetConnect`] with `allow_private_ips: true`.
    pub const fn allow_private_ips(&self) -> bool {
        match self {
            Self::NetConnect {
                allow_private_ips, ..
            } => *allow_private_ips,
            _ => false,
        }
    }
}

/// Complete permission entitlement manifest declared by a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PermissionEntitlements {
    /// Entitlements schema version (must equal [`PERMISSIONS_SCHEMA_VERSION`]).
    #[cfg_attr(feature = "serde", serde(default = "default_schema_version"))]
    pub schema_version: u32,
    /// Custom permissions defined by this plugin under its own namespace.
    #[cfg_attr(feature = "serde", serde(default))]
    pub defines: Vec<PermissionDefinition>,
    /// Permissions required for the plugin to function.
    #[cfg_attr(feature = "serde", serde(default))]
    pub required: Vec<PermissionRequirement>,
    /// Optional permissions that unlock extra features when granted.
    #[cfg_attr(feature = "serde", serde(default))]
    pub optional: Vec<PermissionRequirement>,
}

impl Default for PermissionEntitlements {
    fn default() -> Self {
        Self {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: Vec::new(),
            required: Vec::new(),
            optional: Vec::new(),
        }
    }
}

impl PermissionEntitlements {
    /// Validates all entitlement definitions and requirements against
    /// `owner_plugin_id`, preventing namespace squatting, wildcard targets,
    /// path traversals, and malformed network targets.
    pub fn validate(&self, owner_plugin_id: &str) -> Result<(), String> {
        if self.schema_version != PERMISSIONS_SCHEMA_VERSION {
            return Err(format!(
                "unsupported permissions schema_version {} (expected {})",
                self.schema_version, PERMISSIONS_SCHEMA_VERSION
            ));
        }
        validate_plugin_id(owner_plugin_id)
            .map_err(|e| format!("invalid owner plugin_id '{owner_plugin_id}': {e}"))?;

        let mut seen_defs = BTreeSet::new();
        for def in &self.defines {
            validate_custom_permission_id(&def.name)
                .map_err(|e| format!("invalid custom permission '{}': {e}", def.name))?;
            let (ns, _) = def
                .name
                .split_once(':')
                .expect("validated custom permission contains ':'");
            if ns != owner_plugin_id {
                return Err(format!(
                    "namespace squatting rejected: plugin '{owner_plugin_id}' cannot define '{}'",
                    def.name
                ));
            }
            if !seen_defs.insert(def.name.as_str()) {
                return Err(format!(
                    "duplicate custom permission definition '{}'",
                    def.name
                ));
            }
        }

        for req in self.required.iter().chain(self.optional.iter()) {
            validate_requirement(req)?;
        }

        Ok(())
    }
}

fn validate_requirement(req: &PermissionRequirement) -> Result<(), String> {
    let domain = req.domain();
    let targets = req.targets();
    if targets.is_empty() {
        return Err(format!(
            "permission requirement '{domain}' must declare at least one explicit target"
        ));
    }

    match req {
        PermissionRequirement::FsRead { targets, .. }
        | PermissionRequirement::FsWrite { targets, .. } => {
            for target in targets {
                let t = target.trim();
                if t.is_empty() {
                    return Err(format!("'{domain}' target must not be empty"));
                }
                if t.contains('*') || t.contains('\0') || t.chars().any(|c| c.is_control()) {
                    return Err(format!(
                        "'{domain}' target '{target}' contains forbidden wildcard or control char"
                    ));
                }
                if Path::new(t)
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
                    || t.contains("..")
                {
                    return Err(format!(
                        "'{domain}' target '{target}' must not contain '..' traversal"
                    ));
                }
            }
        }
        PermissionRequirement::NetConnect { targets, .. }
        | PermissionRequirement::NetListen { targets, .. } => {
            for target in targets {
                validate_net_host_port_target(domain, target)?;
            }
        }
        PermissionRequirement::EnvRead { targets, .. }
        | PermissionRequirement::SysExec { targets, .. } => {
            for target in targets {
                let t = target.trim();
                if t.is_empty() {
                    return Err(format!("'{domain}' target must not be empty"));
                }
                if t.contains('*') || t.contains('\0') || t.chars().any(|c| c.is_control()) {
                    return Err(format!(
                        "'{domain}' target '{target}' contains forbidden wildcard or control char"
                    ));
                }
            }
        }
        PermissionRequirement::Custom { targets, .. } => {
            for target in targets {
                validate_custom_permission_id(target).map_err(|e| {
                    format!("invalid custom permission target '{target}': {e}")
                })?;
            }
        }
    }

    Ok(())
}

fn validate_net_host_port_target(domain: &str, target: &str) -> Result<(), String> {
    let t = target.trim();
    if t.is_empty()
        || t.contains('*')
        || t.contains('\0')
        || t.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "'{domain}' target '{target}' must be an exact host:port without wildcards or whitespace"
        ));
    }

    let (host, port_str) = if let Some(rest) = t.strip_prefix('[') {
        let Some((ipv6, after)) = rest.split_once("]:") else {
            return Err(format!(
                "'{domain}' IPv6 target '{target}' must use explicit `[ipv6]:port` syntax"
            ));
        };
        if ipv6.is_empty() {
            return Err(format!("'{domain}' target '{target}' has empty IPv6 host"));
        }
        (ipv6, after)
    } else {
        let Some((h, p)) = t.rsplit_once(':') else {
            return Err(format!(
                "'{domain}' target '{target}' must include an explicit `:port`"
            ));
        };
        if h.is_empty() || h.contains(':') {
            return Err(format!(
                "'{domain}' target '{target}' has malformed host (bracket IPv6 addresses)"
            ));
        }
        (h, p)
    };

    if host.contains('/') || host.contains('@') {
        return Err(format!(
            "'{domain}' target '{target}' must be a bare host:port, not a URL"
        ));
    }
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "'{domain}' target '{target}' has non-numeric port"
        ));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("'{domain}' target '{target}' has out-of-range port"))?;
    if port == 0 {
        return Err(format!(
            "'{domain}' target '{target}' port must be in 1..=65535"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_namespaces_exact_and_prefixed_are_rejected() {
        for ns in ["cordis", "fs", "net", "env", "sys", "wasi"] {
            assert!(
                validate_custom_permission_id(&format!("{ns}:read")).is_err(),
                "exact reserved namespace `{ns}` must be rejected"
            );
            assert!(
                validate_custom_permission_id(&format!("{ns}.sub:read")).is_err(),
                "sub-namespace `{ns}.sub` must be rejected"
            );
        }
        // Non-reserved namespaces sharing a prefix string without `.` separator are allowed.
        assert!(validate_custom_permission_id("filesystem:read").is_ok());
        assert!(validate_custom_permission_id("db.sqlite:write").is_ok());
    }

    #[test]
    fn validate_relative_locales_path_enforces_confinement() {
        assert!(validate_relative_locales_path("locales").is_ok());
        assert!(validate_relative_locales_path("assets/locales/en.json").is_ok());

        for bad in [
            "",
            "/etc/locales",
            "../locales",
            "locales/../secret",
            "locales\\en.json",
            "C:locales",
            "locales\0bad",
            "locales\nbad",
        ] {
            assert!(
                validate_relative_locales_path(bad).is_err(),
                "locales path `{bad:?}` must be rejected"
            );
        }
    }

    #[test]
    fn sanitize_localized_display_strips_ansi_bidi_and_truncates() {
        let dirty = "\x1b[31mRead\x1b[0m \u{202E}secret\u{200B}\n\trecords\x1b]0;title\x07";
        assert_eq!(sanitize_localized_display(dirty), "Read secret records");

        let huge = "a".repeat(MAX_LOCALIZED_TEXT_CHARS + 50);
        assert_eq!(sanitize_localized_display(&huge).chars().count(), MAX_LOCALIZED_TEXT_CHARS);
    }

    #[test]
    fn entitlements_validation_rejects_squatting_and_bad_targets() {
        let squat = PermissionEntitlements {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: vec![PermissionDefinition {
                name: "other.plugin:admin".to_owned(),
                level: PermissionLevel::Dangerous,
                description: LocalizedText::Plain("Spoof".to_owned()),
            }],
            required: vec![],
            optional: vec![],
        };
        assert!(squat.validate("org.good.plugin").is_err());

        let wildcard_net = PermissionEntitlements {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: vec![],
            required: vec![PermissionRequirement::NetConnect {
                targets: vec!["*.example.com:443".to_owned()],
                reason: LocalizedText::Plain("Wildcard".to_owned()),
                allow_private_ips: false,
            }],
            optional: vec![],
        };
        assert!(wildcard_net.validate("org.good.plugin").is_err());

        let valid = PermissionEntitlements {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: vec![PermissionDefinition {
                name: "org.good.plugin:query".to_owned(),
                level: PermissionLevel::Normal,
                description: LocalizedText::Plain("Query data".to_owned()),
            }],
            required: vec![
                PermissionRequirement::NetConnect {
                    targets: vec!["api.example.com:443".to_owned(), "[::1]:8080".to_owned()],
                    reason: LocalizedText::Plain("API".to_owned()),
                    allow_private_ips: false,
                },
                PermissionRequirement::NetListen {
                    targets: vec!["127.0.0.1:8080".to_owned()],
                    reason: LocalizedText::Plain("Local webhook".to_owned()),
                },
            ],
            optional: vec![],
        };
        assert!(valid.validate("org.good.plugin").is_ok());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn requirement_serde_tag_and_allow_private_ips_scoping() {
        let req = PermissionRequirement::NetConnect {
            targets: vec!["api.example.com:443".to_owned()],
            reason: LocalizedText::Plain("Call API".to_owned()),
            allow_private_ips: true,
        };
        assert_eq!(req.domain(), "net.connect");
        assert!(req.allow_private_ips());

        let listen = PermissionRequirement::NetListen {
            targets: vec!["127.0.0.1:8080".to_owned()],
            reason: LocalizedText::Plain("Bind".to_owned()),
        };
        assert_eq!(listen.domain(), "net.listen");
        assert!(!listen.allow_private_ips());
    }
}
