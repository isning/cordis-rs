//! Frozen Cordis Plugin ABI v1 contracts: version/capability negotiation,
//! unified status codes, W3C Trace Context, host-stamped caller identity,
//! `LocalizedText` i18n, and iOS/Android-style declarative permission manifests.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Frozen ABI v1 major version.
pub const ABI_MAJOR: u16 = 1;
/// Frozen ABI v1 minor version (additive, backward-compatible).
pub const ABI_MINOR: u16 = 0;

/// Permission entitlement manifest schema version.
pub const PERMISSIONS_SCHEMA_VERSION: u32 = 1;

/// Maximum displayed character count for plugin-supplied localized text
/// in approval prompts (anti-spoofing guard).
pub const MAX_LOCALIZED_TEXT_CHARS: usize = 256;

/// Capability bitmask constants negotiated during plugin load handshake.
pub mod caps {
    /// Typed service RPC calls and provision.
    pub const CAP_RPC: u64 = 1 << 0;
    /// Typed event publish/subscribe.
    pub const CAP_EVENTS: u64 = 1 << 1;
    /// Bounded backpressured cross-boundary streams.
    pub const CAP_STREAMS: u64 = 1 << 2;
    /// JSON Schema Draft 2020-12 configuration export.
    pub const CAP_CONFIG_SCHEMA: u64 = 1 << 3;
    /// W3C Trace Context (`traceparent` / `tracestate`) propagation.
    pub const CAP_TRACING_CONTEXT: u64 = 1 << 4;
    /// Declarative iOS/Android-style sandbox & custom permissions.
    pub const CAP_PERMISSIONS: u64 = 1 << 5;

    /// Full v1 capability set supported by a production Cordis host.
    pub const CAP_ALL_V1: u64 = CAP_RPC
        | CAP_EVENTS
        | CAP_STREAMS
        | CAP_CONFIG_SCHEMA
        | CAP_TRACING_CONTEXT
        | CAP_PERMISSIONS;
}

/// Unified ABI v1 status/error codes shared across `stabby`, WIT, and C ABI.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AbiStatusCode {
    /// Operation succeeded.
    Ok = 0,
    /// Caller supplied an invalid argument or malformed payload.
    InvalidArg = 1,
    /// Target plugin, service, method, or stream handle was not found.
    NotFound = 2,
    /// Operation denied by `PermissionChecker` or host trust policy.
    PermissionDenied = 3,
    /// Operation exceeded its deadline or Wasm epoch timeout.
    Timeout = 4,
    /// Operation was cancelled (e.g. caller dropped or `drain_timeout` forced cancel).
    Cancelled = 5,
    /// Bounded stream or call reservation queue is full.
    BackpressureFull = 6,
    /// Resource quota exceeded (Wasm memory, fuel, stream limit, or container disk quota).
    QuotaExceeded = 7,
    /// Target plugin instance is draining for hot reload (`retryable = true`).
    Draining = 8,
    /// Internal plugin or host failure.
    Internal = 9,
    /// ABI version, struct size, required capability, or service fingerprint mismatch.
    AbiMismatch = 10,
}

impl AbiStatusCode {
    /// Convert a raw `u32` ABI status code into `AbiStatusCode`.
    #[must_use]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Ok),
            1 => Some(Self::InvalidArg),
            2 => Some(Self::NotFound),
            3 => Some(Self::PermissionDenied),
            4 => Some(Self::Timeout),
            5 => Some(Self::Cancelled),
            6 => Some(Self::BackpressureFull),
            7 => Some(Self::QuotaExceeded),
            8 => Some(Self::Draining),
            9 => Some(Self::Internal),
            10 => Some(Self::AbiMismatch),
            _ => None,
        }
    }

    /// Return whether callers should treat this status as retryable by default.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::Timeout | Self::BackpressureFull | Self::Draining)
    }
}

/// Validate a plugin identifier against path-traversal and namespace-squatting
/// attacks (`^[a-z0-9][a-z0-9._-]{0,63}$`, no `..`, `/`, or `\`).
///
/// NOTE: Keep acceptance rules aligned with `cordis_plugin_macros::validate_plugin_id_str`
/// (which intentionally avoids depending on `cordis-plugin-abi` to keep the proc-macro
/// build graph free of `serde`/`stabby` and preserve span-specific compile diagnostics).
pub fn validate_plugin_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() || id.len() > 64 {
        return Err("plugin_id must be 1..=64 ASCII characters");
    }
    let bytes = id.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err("plugin_id must start with lowercase ASCII letter or digit");
    }
    if matches!(bytes[bytes.len() - 1], b'.' | b'-') {
        return Err("plugin_id must not end with '.' or '-'");
    }
    if id.contains("..") {
        return Err("plugin_id must not contain '..'");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("plugin_id may only contain [a-z0-9._-]");
    }
    Ok(())
}

/// Validates a third-party custom permission ID (`<namespace>:<action>`).
///
/// Rejects reserved built-in namespaces (`cordis`, `fs`, `net`, `env`, `sys`, `wasi`)
/// and invalid identifier characters.
pub fn validate_permission_id(id: &str) -> Result<(), &'static str> {
    let Some((ns, action)) = id.split_once(':') else {
        return Err("custom permission id must have '<namespace>:<action>' format");
    };
    if action.contains(':') {
        return Err("custom permission id must contain exactly one ':'");
    }
    validate_plugin_id(ns)?;
    validate_plugin_id(action)?;
    const RESERVED: &[&str] = &["cordis", "fs", "net", "env", "sys", "wasi"];
    if RESERVED.iter().any(|prefix| {
        ns == *prefix || ns.strip_prefix(*prefix).is_some_and(|rest| rest.starts_with('.'))
    }) {
        return Err("custom permission namespace cannot use a reserved built-in prefix");
    }
    Ok(())
}

/// Negotiate ABI version and capability bitmask between host and plugin.
///
/// Enforces:
/// - `plugin_major == host_major`
/// - `plugin_minor <= host_minor`
/// - `(plugin_required_caps & !host_caps) == 0`
///
/// Returns the negotiated capability intersection `(plugin_required_caps | plugin_optional_caps) & host_caps`.
pub const fn negotiate_abi(
    host_major: u16,
    host_minor: u16,
    host_caps: u64,
    plugin_major: u16,
    plugin_minor: u16,
    plugin_required_caps: u64,
    plugin_optional_caps: u64,
) -> Result<u64, AbiStatusCode> {
    if plugin_major != host_major || plugin_minor > host_minor {
        return Err(AbiStatusCode::AbiMismatch);
    }
    if (plugin_required_caps & !host_caps) != 0 {
        return Err(AbiStatusCode::AbiMismatch);
    }
    Ok((plugin_required_caps | plugin_optional_caps) & host_caps)
}

/// Standard W3C Trace Context propagated across plugin boundaries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct W3cTraceContext {
    /// W3C `traceparent` header value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
    /// W3C `tracestate` header value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracestate: Option<String>,
}

/// Per-call metadata carried across every Cordis plugin boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallMeta {
    /// Optional relative deadline in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// W3C Trace Context for distributed tracing.
    #[serde(default)]
    pub trace: W3cTraceContext,
    /// Host-stamped direct caller plugin ID (read-only for callee; ignored and
    /// overwritten by the host on outbound calls to prevent spoofing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_plugin_id: Option<String>,
}

/// Dedicated per-plugin sandbox container subdirectory kinds (iOS App Container model).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ContainerDirKind {
    /// Persistent plugin data (`${DATA_DIR}/plugins/<plugin_id>/data`).
    Data = 0,
    /// Purgeable cache (`${DATA_DIR}/plugins/<plugin_id>/cache`).
    Cache = 1,
    /// Ephemeral scratch directory (`${DATA_DIR}/plugins/<plugin_id>/tmp`).
    Tmp = 2,
}

/// Localized text field accepting either a plain string or a BCP 47 locale map
/// (e.g. `{ "default": "...", "zh-CN": "..." }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LocalizedText {
    /// Single-language plain text (equivalent to `"default"`).
    Plain(String),
    /// BCP 47 language-tag map with `"default"` fallback.
    Map(BTreeMap<String, String>),
}

impl LocalizedText {
    /// Construct a plain single-language `LocalizedText`.
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        Self::Plain(text.into())
    }

    /// Resolve the best display string for `locale` using deterministic BCP 47
    /// fallback: exact match (case-insensitive, `_` normalized to `-`) ->
    /// primary language prefix -> `"default"` -> `"en"` -> first entry.
    #[must_use]
    pub fn resolve(&self, locale: &str) -> String {
        let raw = match self {
            Self::Plain(s) => s.as_str(),
            Self::Map(map) => {
                let norm_locale = locale.trim().replace('_', "-").to_ascii_lowercase();
                let primary = norm_locale.split('-').next().unwrap_or("");
                let lookup_ci = |needle: &str| -> Option<&str> {
                    if needle.is_empty() {
                        return None;
                    }
                    map.iter()
                        .find(|(k, _)| k.trim().replace('_', "-").eq_ignore_ascii_case(needle))
                        .map(|(_, v)| v.as_str())
                };
                map.get(locale)
                    .map(String::as_str)
                    .or_else(|| lookup_ci(&norm_locale))
                    .or_else(|| lookup_ci(primary))
                    .or_else(|| map.get("default").map(String::as_str))
                    .or_else(|| map.get("en").map(String::as_str))
                    .or_else(|| map.values().next().map(String::as_str))
                    .unwrap_or("")
            }
        };
        sanitize_localized_display(raw)
    }
}

/// Strip ASCII/Unicode control characters, Unicode Bidi spoofing/zero-width
/// format characters, and ANSI CSI/OSC escape sequences, and truncate to
/// `MAX_LOCALIZED_TEXT_CHARS` to prevent approval-prompt spoofing.
#[must_use]
pub fn sanitize_localized_display(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_LOCALIZED_TEXT_CHARS));
    let mut chars = input.chars().peekable();
    let mut count = 0usize;

    while let Some(ch) = chars.next() {
        if count >= MAX_LOCALIZED_TEXT_CHARS {
            break;
        }
        if ch == '\x1b' {
            // Skip ANSI CSI (`\x1b[...final`) or OSC (`\x1b]...(\x07|\x1b\\)`)
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                            if c == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if matches!(
            ch,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        ) {
            continue;
        }
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') && !out.ends_with(' ') {
                out.push(' ');
                count += 1;
            }
            continue;
        }
        out.push(ch);
        count += 1;
    }
    out.trim().to_owned()
}

/// Protection level for Android-style third-party custom permission definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionLevel {
    /// Low-risk capability; auto-granted under standard policies.
    Normal,
    /// High-risk capability; denied by default under `strict` and requires approval under `prompt`.
    Dangerous,
}

/// Third-party custom permission defined by a provider plugin (`<plugin_id>:<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDefinition {
    /// Short permission name (namespaced automatically as `<plugin_id>:<name>`).
    pub name: String,
    /// Protection level (`normal` or `dangerous`).
    pub level: PermissionLevel,
    /// Localized user-facing description.
    pub description: LocalizedText,
}

/// Permission request declared in a plugin's `required` or `optional` entitlements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRequirement {
    /// Coarse domain (`fs.read`, `fs.write`, `net.connect`, `net.listen`, `env.read`, `sys.exec`, `custom`).
    pub domain: String,
    /// Target patterns (paths, `host:port`, env keys, executable names, or `<provider>:<perm>`).
    pub targets: Vec<String>,
    /// Localized justification displayed during approval prompts.
    pub reason: LocalizedText,
    /// Optional override for `net.connect` permitting private/loopback IP ranges (default `false`).
    #[serde(default)]
    pub allow_private_ips: bool,
}

/// Complete declarative permission entitlements manifest (`schema_version = 1`),
/// shared identically between Rust `AbiHeader` and JS `package.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionEntitlements {
    /// Manifest schema version (must be `PERMISSIONS_SCHEMA_VERSION`).
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Custom permissions defined by this plugin under `<plugin_id>:*`.
    #[serde(default)]
    pub defines: Vec<PermissionDefinition>,
    /// Mandatory permissions; plugin fails to load if any is denied.
    #[serde(default)]
    pub required: Vec<PermissionRequirement>,
    /// Optional permissions; plugin degrades gracefully if denied.
    #[serde(default)]
    pub optional: Vec<PermissionRequirement>,
}

const fn default_schema_version() -> u32 {
    PERMISSIONS_SCHEMA_VERSION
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
    /// Validate manifest invariants for `plugin_id`:
    /// - `plugin_id` is valid (`validate_plugin_id`)
    /// - `schema_version == 1`
    /// - `defines` names contain no `:` (prevents namespace squatting of `cordis:*` or other plugins)
    /// - `fs.*` targets contain no `..` or `*`
    /// - `env.read` targets contain no `*`
    pub fn validate(&self, plugin_id: &str) -> Result<(), String> {
        validate_plugin_id(plugin_id).map_err(str::to_owned)?;
        if self.schema_version != PERMISSIONS_SCHEMA_VERSION {
            return Err(format!(
                "unsupported permissions schema_version: {} (expected {})",
                self.schema_version, PERMISSIONS_SCHEMA_VERSION
            ));
        }
        let mut seen_defines = std::collections::HashSet::<&str>::new();
        for def in &self.defines {
            if def.name.is_empty() || def.name.contains(':') || validate_plugin_id(&def.name).is_err() {
                return Err(format!(
                    "invalid custom permission name '{}' for plugin '{}': must be a valid short identifier without ':'",
                    def.name, plugin_id
                ));
            }
            if !seen_defines.insert(def.name.as_str()) {
                return Err(format!(
                    "duplicate custom permission name '{}' for plugin '{}'",
                    def.name, plugin_id
                ));
            }
            let full_id = format!("{plugin_id}:{}", def.name);
            validate_permission_id(&full_id).map_err(|e| {
                format!(
                    "invalid namespaced custom permission '{full_id}' for plugin '{plugin_id}': {e}"
                )
            })?;
        }
        for req in self.required.iter().chain(self.optional.iter()) {
            match req.domain.as_str() {
                "fs.read" | "fs.write" => {
                    if req.targets.is_empty() {
                        return Err(format!("domain '{}' requires at least one target", req.domain));
                    }
                    for t in &req.targets {
                        if t.is_empty() || t.contains('\0') || t.contains("..") || t.contains('*') {
                            return Err(format!(
                                "invalid {} target '{}': empty, NUL, '..', and '*' are forbidden",
                                req.domain, t
                            ));
                        }
                    }
                }
                "env.read" => {
                    if req.targets.is_empty() {
                        return Err("domain 'env.read' requires at least one target".to_owned());
                    }
                    for t in &req.targets {
                        if t.is_empty() || t.contains('\0') || t.contains('*') {
                            return Err(format!(
                                "invalid env.read target '{}': empty, NUL, and wildcards are forbidden",
                                t
                            ));
                        }
                    }
                }
                "net.connect" | "net.listen" => {
                    if req.targets.is_empty() {
                        return Err(format!("domain '{}' requires at least one target", req.domain));
                    }
                    for t in &req.targets {
                        let Some((host, port_str)) = t.rsplit_once(':') else {
                            return Err(format!(
                                "invalid {} target '{}': explicit host:port required",
                                req.domain, t
                            ));
                        };
                        let port_ok = !port_str.is_empty()
                            && port_str.bytes().all(|b| b.is_ascii_digit())
                            && port_str.parse::<u16>().is_ok_and(|p| p > 0);
                        let host_ok = if host.starts_with('[') || host.ends_with(']') {
                            host.strip_prefix('[')
                                .and_then(|s| s.strip_suffix(']'))
                                .is_some_and(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok())
                        } else {
                            !host.is_empty()
                                && host.len() <= 253
                                && !host.contains("..")
                                && host.split('.').all(|label| {
                                    !label.is_empty()
                                        && label.len() <= 63
                                        && !label.starts_with('-')
                                        && !label.ends_with('-')
                                        && label
                                            .bytes()
                                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                                })
                        };
                        if !host_ok || !port_ok {
                            return Err(format!(
                                "invalid {} target '{}': explicit non-wildcard host (or bracketed IPv6) and valid numeric port (1..=65535) required",
                                req.domain, t
                            ));
                        }
                    }
                }
                "sys.exec" => {
                    if req.targets.is_empty() {
                        return Err("domain 'sys.exec' requires at least one target".to_owned());
                    }
                    for t in &req.targets {
                        if t.is_empty() || t.contains('\0') || t.contains('*') {
                            return Err(format!("invalid target '{t}' in domain sys.exec"));
                        }
                    }
                }
                "custom" => {
                    if req.targets.is_empty() {
                        return Err("domain 'custom' requires at least one target".to_owned());
                    }
                    for t in &req.targets {
                        validate_permission_id(t).map_err(|e| {
                            format!("invalid custom permission target '{t}': {e}")
                        })?;
                    }
                }
                other if other.contains(':') => {
                    validate_permission_id(other).map_err(|e| {
                        format!("invalid custom permission domain '{other}': {e}")
                    })?;
                    for t in &req.targets {
                        if t.is_empty() || t.contains('\0') || t.contains('*') {
                            return Err(format!("invalid target in domain {}", req.domain));
                        }
                    }
                }
                other => {
                    return Err(format!("unknown permission domain '{other}'"));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_entitlements_reject_signed_port_and_unbracketed_ipv6() {
        let make = |target: &str| PermissionEntitlements {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: vec![],
            required: vec![PermissionRequirement {
                domain: "net.connect".to_owned(),
                targets: vec![target.to_owned()],
                allow_private_ips: false,
                reason: LocalizedText::plain("test"),
            }],
            optional: vec![],
        };

        assert!(make("example.com:443").validate("demo.plugin").is_ok());
        assert!(make("[::1]:8080").validate("demo.plugin").is_ok());
        assert!(make("[2001:db8::1]:443").validate("demo.plugin").is_ok());

        // Signed port and zero port must be rejected.
        assert!(make("example.com:+80").validate("demo.plugin").is_err());
        assert!(make("example.com:0").validate("demo.plugin").is_err());
        // Unbracketed IPv6 and malformed bracketed IPv6 must be rejected.
        assert!(make("::1:8080").validate("demo.plugin").is_err());
        assert!(make("[not-an-ip]:8080").validate("demo.plugin").is_err());
        assert!(make("[::1:8080").validate("demo.plugin").is_err());
    }

    #[test]
    fn plugin_id_validation_blocks_path_traversal() {
        assert!(validate_plugin_id("plugin-db").is_ok());
        assert!(validate_plugin_id("cordis.cache_v1").is_ok());
        assert!(validate_plugin_id("../etc").is_err());
        assert!(validate_plugin_id("a/b").is_err());
        assert!(validate_plugin_id("a..b").is_err());
        assert!(validate_plugin_id("UpperCase").is_err());
        assert!(validate_plugin_id("").is_err());
    }

    #[test]
    fn abi_negotiation_enforces_major_minor_and_required_caps() {
        let negotiated = negotiate_abi(
            ABI_MAJOR,
            ABI_MINOR,
            caps::CAP_ALL_V1,
            1,
            0,
            caps::CAP_RPC | caps::CAP_PERMISSIONS,
            caps::CAP_STREAMS | (1 << 60),
        )
        .expect("compatible v1 plugin negotiates");
        assert_eq!(
            negotiated,
            caps::CAP_RPC | caps::CAP_PERMISSIONS | caps::CAP_STREAMS
        );

        assert_eq!(
            negotiate_abi(1, 0, caps::CAP_ALL_V1, 2, 0, caps::CAP_RPC, 0),
            Err(AbiStatusCode::AbiMismatch)
        );
        assert_eq!(
            negotiate_abi(1, 0, caps::CAP_RPC, 1, 0, caps::CAP_STREAMS, 0),
            Err(AbiStatusCode::AbiMismatch)
        );
    }

    #[test]
    fn localized_text_resolves_bcp47_and_strips_ansi_spoofing() {
        let mut map = BTreeMap::new();
        map.insert("default".into(), "Default desc".into());
        map.insert("zh".into(), "中文主语言".into());
        map.insert("zh-CN".into(), "\x1b[31m允许写入\x1b[0m\n业务表".into());
        let txt = LocalizedText::Map(map);
        assert_eq!(txt.resolve("zh-CN"), "允许写入 业务表");
        assert_eq!(txt.resolve("zh-TW"), "中文主语言");
        assert_eq!(txt.resolve("fr-FR"), "Default desc");
    }

    #[test]
    fn entitlements_validation_blocks_namespace_squatting_and_wildcards() {
        let mut ent = PermissionEntitlements::default();
        ent.defines.push(PermissionDefinition {
            name: "cordis:admin".into(),
            level: PermissionLevel::Dangerous,
            description: LocalizedText::plain("spoof"),
        });
        assert!(ent.validate("plugin-db").is_err());

        let valid = PermissionEntitlements {
            schema_version: 1,
            defines: vec![PermissionDefinition {
                name: "sql.write".into(),
                level: PermissionLevel::Dangerous,
                description: LocalizedText::plain("Allow SQL write"),
            }],
            required: vec![PermissionRequirement {
                domain: "net.connect".into(),
                targets: vec!["api.openai.com:443".into()],
                reason: LocalizedText::plain("Call OpenAI"),
                allow_private_ips: false,
            }],
            optional: vec![],
        };
        assert!(valid.validate("plugin-db").is_ok());
    }

    #[test]
    fn entitlements_validation_rejects_duplicate_define_names() {
        let ent = PermissionEntitlements {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: vec![
                PermissionDefinition {
                    name: "sql.write".into(),
                    level: PermissionLevel::Dangerous,
                    description: LocalizedText::plain("First"),
                },
                PermissionDefinition {
                    name: "sql.write".into(),
                    level: PermissionLevel::Normal,
                    description: LocalizedText::plain("Duplicate"),
                },
            ],
            required: vec![],
            optional: vec![],
        };
        assert!(ent.validate("plugin-db").is_err());
    }

    #[test]
    fn net_entitlements_enforce_strict_ascii_hostname_labels() {
        let make = |target: &str| PermissionEntitlements {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            defines: vec![],
            required: vec![PermissionRequirement {
                domain: "net.connect".to_owned(),
                targets: vec![target.to_owned()],
                allow_private_ips: false,
                reason: LocalizedText::plain("test"),
            }],
            optional: vec![],
        };

        // Valid hostnames, IPv4, and bracketed IPv6 pass.
        assert!(make("api.example-1.com:443").validate("demo.plugin").is_ok());
        assert!(make("127.0.0.1:8080").validate("demo.plugin").is_ok());
        assert!(make("[2001:db8::1]:443").validate("demo.plugin").is_ok());

        // '@', '/', Unicode Bidi/control chars, leading/trailing '-', and '..' must be rejected.
        assert!(make("user@example.com:443").validate("demo.plugin").is_err());
        assert!(make("example.com/path:443").validate("demo.plugin").is_err());
        assert!(make("exam\u{202E}ple.com:443").validate("demo.plugin").is_err());
        assert!(make("-bad.example.com:443").validate("demo.plugin").is_err());
        assert!(make("bad-.example.com:443").validate("demo.plugin").is_err());
        assert!(make("a..b.com:443").validate("demo.plugin").is_err());
    }
}
