//! Official JS/TS `package.json` permission auto-assembly and V8 runtime ops enforcement.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use cordis_permissions::{
    ContainerDirs, PermissionChecker, PermissionGrant, PermissionLockEntry, PermissionPolicyConfig,
};
use cordis_plugin_abi::v1::{PermissionEntitlements, validate_plugin_id};
use deno_core::{JsRuntime, OpState, op2};
use serde::Deserialize;

use crate::{MAX_JS_FS_BYTES, MAX_JS_MANIFEST_BYTES};

/// Parsed plugin metadata and entitlements discovered from an official JS/TS package directory.
#[derive(Debug, Clone)]
pub struct JsPackageEntitlements {
    /// Canonical plugin ID (normalized from `package.json` `cordis.plugin_id` or `name`).
    pub plugin_id: String,
    /// Optional relative locales directory path.
    pub locales: Option<String>,
    /// Declarative sandbox permissions.
    pub permissions: PermissionEntitlements,
}

#[derive(Debug, Deserialize)]
struct OfficialPackageJson {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cordis: Option<OfficialPackageCordisSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OfficialPackageCordisSection {
    #[serde(default)]
    plugin_id: Option<String>,
    #[serde(default)]
    locales: Option<String>,
    #[serde(default)]
    permissions: Option<PermissionEntitlements>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompanionManifestJson {
    plugin_id: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    locales: Option<String>,
    #[serde(default)]
    permissions: PermissionEntitlements,
}

fn read_optional_manifest_file(
    pkg_dir: &cordis_bundle::ConfinedDir,
    filename: &str,
) -> Result<Option<String>> {
    let rel = cordis_bundle::SafeRelPath::parse_single_filename(filename)
        .map_err(|e| anyhow!("invalid manifest filename '{filename}': {e}"))?;
    match pkg_dir.read_file_utf8_bounded(&rel, MAX_JS_MANIFEST_BYTES as u64) {
        Ok(raw) => Ok(Some(raw)),
        Err(cordis_bundle::SafeFsError::Io { ref source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(err) => Err(anyhow!(
            "read {}: {err}",
            pkg_dir.root().join(filename).display()
        )),
    }
}

/// Discovers and validates permissions for an official Cordis JS/TS plugin package.
///
/// Precedence:
/// 1. `package.json` -> `cordis.permissions` (official Cordis JS/TS package convention).
/// 2. Companion `cordis.plugin.json` in `package_root`.
/// 3. Empty restricted entitlements (fail-closed) if `package.json` exists without permissions.
pub fn load_js_package_entitlements(package_root: &Path) -> Result<JsPackageEntitlements> {
    let pkg_dir = cordis_bundle::ConfinedDir::open_root(package_root)
        .with_context(|| format!("open confined package root {}", package_root.display()))?;
    let pkg_json_path = pkg_dir.root().join("package.json");

    if let Some(raw) = read_optional_manifest_file(&pkg_dir, "package.json")? {
        let pkg: OfficialPackageJson = serde_json::from_str(&raw)
            .with_context(|| format!("parse {}", pkg_json_path.display()))?;

        let cordis_plugin_id = pkg.cordis.as_ref().and_then(|c| c.plugin_id.clone());
        let cordis_locales = pkg.cordis.as_ref().and_then(|c| c.locales.clone());
        if let Some(ref loc) = cordis_locales {
            validate_safe_locales_dir(&pkg_dir, loc)?;
        }

        if let Some(cordis) = pkg.cordis
            && let Some(permissions) = cordis.permissions
        {
            let plugin_id = normalize_js_plugin_id(
                cordis
                    .plugin_id
                    .as_deref()
                    .or(pkg.name.as_deref())
                    .ok_or_else(|| anyhow!("package.json missing `name` or `cordis.plugin_id`"))?,
            )?;
            permissions
                .validate(&plugin_id)
                .map_err(|e| anyhow!("invalid permissions in package.json: {e}"))?;
            return Ok(JsPackageEntitlements {
                plugin_id,
                locales: cordis.locales,
                permissions,
            });
        }

        if let Some(companion) = load_optional_companion_manifest(&pkg_dir)? {
            if let Some(expected_raw) = cordis_plugin_id.as_deref().or(pkg.name.as_deref()) {
                let expected = normalize_js_plugin_id(expected_raw)?;
                if companion.plugin_id != expected {
                    return Err(anyhow!(
                        "companion cordis.plugin.json plugin_id '{}' does not match package.json '{}'",
                        companion.plugin_id,
                        expected
                    ));
                }
            }
            return Ok(companion);
        }

        let plugin_id = normalize_js_plugin_id(
            cordis_plugin_id
                .as_deref()
                .or(pkg.name.as_deref())
                .ok_or_else(|| anyhow!("package.json missing `name` or `cordis.plugin_id`"))?,
        )?;
        let permissions = PermissionEntitlements::default();
        permissions
            .validate(&plugin_id)
            .map_err(|e| anyhow!("invalid default permissions: {e}"))?;
        return Ok(JsPackageEntitlements {
            plugin_id,
            locales: cordis_locales,
            permissions,
        });
    }

    if let Some(companion) = load_optional_companion_manifest(&pkg_dir)? {
        return Ok(companion);
    }

    Err(anyhow!(
        "no package.json or cordis.plugin.json found in {}",
        package_root.display()
    ))
}

fn load_optional_companion_manifest(
    pkg_dir: &cordis_bundle::ConfinedDir,
) -> Result<Option<JsPackageEntitlements>> {
    let Some(raw) = read_optional_manifest_file(pkg_dir, "cordis.plugin.json")? else {
        return Ok(None);
    };
    let path = pkg_dir.root().join("cordis.plugin.json");
    let m: CompanionManifestJson =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    validate_plugin_id(&m.plugin_id).map_err(|e| anyhow!("invalid plugin_id: {e}"))?;
    if let Some(ref ver) = m.version {
        cordis_permissions::validate_semver_version(ver)
            .map_err(|e| anyhow!("invalid companion version '{ver}': {e}"))?;
    }
    if let Some(ref loc) = m.locales {
        validate_safe_locales_dir(pkg_dir, loc)?;
    }
    m.permissions
        .validate(&m.plugin_id)
        .map_err(|e| anyhow!("invalid companion permissions: {e}"))?;
    Ok(Some(JsPackageEntitlements {
        plugin_id: m.plugin_id,
        locales: m.locales,
        permissions: m.permissions,
    }))
}

fn validate_safe_locales_dir(pkg_dir: &cordis_bundle::ConfinedDir, locales: &str) -> Result<()> {
    cordis_permissions_contract::validate_relative_locales_path(locales).map_err(|e| {
        anyhow!(
            "invalid locales directory '{locales}': must be a relative path inside the package root ({e})"
        )
    })?;
    let rel = cordis_bundle::SafeRelPath::parse(locales).map_err(|e| {
        anyhow!(
            "invalid locales directory '{locales}': must be a relative path inside the package root ({e})"
        )
    })?;
    match pkg_dir.open_subdir(&rel) {
        Ok(_sub) => Ok(()),
        Err(cordis_bundle::SafeFsError::Io { ref source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(err) => Err(anyhow!(
            "locales directory '{locales}' escapes package root or is not a safe directory: {err}"
        )),
    }
}

fn normalize_js_plugin_id(raw: &str) -> Result<String> {
    let normalized = raw
        .trim()
        .trim_start_matches('@')
        .replace('/', ".")
        .to_ascii_lowercase();
    validate_plugin_id(&normalized)
        .map_err(|e| anyhow!("cannot normalize JS package name '{raw}' to plugin_id: {e}"))?;
    Ok(normalized)
}

/// Host state attached to a confined V8 compatibility runtime for ops-level permission enforcement.
pub struct JsSandboxState {
    /// Compiled permission checker for this JS plugin.
    pub checker: Arc<PermissionChecker>,
    /// Canonicalized root directory of the confined JS/TS plugin package.
    pub package_root: PathBuf,
    /// Scoped host environment variables visible to `op_cordis_env_get`.
    pub host_env: BTreeMap<String, String>,
}

/// Classification of a foreign JS event wire key produced by frozen `src/host.js` `foreignEventKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ForeignEventTarget {
    /// Ordinary string or `Symbol.for(...)` event name governed by `<domain>:<name>`.
    Scoped(String),
    /// Unregistered local `Symbol(...)` (`symbol/<nonzero-id>`), governed by unscoped domain grant.
    LocalSymbol,
    /// Framework dispatch prelude (`internal/dispatch`) emitted by `host.js` before callbacks.
    FrameworkDispatch,
    /// Internal framework lifecycle notifications (`internal/plugin`, `internal/service`, etc.).
    FrameworkLifecycle(String),
}

impl ForeignEventTarget {
    pub(crate) fn parse(encoded: &str) -> std::result::Result<Self, deno_error::JsErrorBox> {
        if let Some(digits) = encoded.strip_prefix("symbol/") {
            if !digits.bytes().all(|b| b.is_ascii_digit()) || digits.parse::<NonZeroU64>().is_err()
            {
                return Err(deno_error::JsErrorBox::type_error(format!(
                    "malformed foreign symbol event key '{encoded}'"
                )));
            }
            return Ok(Self::LocalSymbol);
        }
        if let Some(json_str) = encoded
            .strip_prefix("string/")
            .or_else(|| encoded.strip_prefix("registered/"))
        {
            let decoded: String = serde_json::from_str(json_str).map_err(|_| {
                deno_error::JsErrorBox::type_error(format!(
                    "malformed foreign event key '{encoded}'"
                ))
            })?;
            if decoded == "internal/dispatch" {
                return Ok(Self::FrameworkDispatch);
            }
            if decoded.starts_with("internal/") {
                return Ok(Self::FrameworkLifecycle(decoded));
            }
            return Ok(Self::Scoped(decoded));
        }
        Err(deno_error::JsErrorBox::type_error(format!(
            "malformed foreign event key '{encoded}'"
        )))
    }

    pub(crate) fn permission_scope(&self) -> Option<String> {
        match self {
            Self::Scoped(name) | Self::FrameworkLifecycle(name) => Some(name.clone()),
            Self::FrameworkDispatch => Some("internal/dispatch".to_owned()),
            Self::LocalSymbol => None,
        }
    }
}

fn checker_has_domain_or_any_scope(checker: &PermissionChecker, canon_domain: &str) -> bool {
    if checker.is_domain_active(canon_domain) {
        return true;
    }
    let rules = checker.rules();
    if cordis_permissions::is_permission_denied_in_set(rules.denied_permissions(), canon_domain) {
        return false;
    }
    let mut prefix = String::with_capacity(canon_domain.len() + 1);
    prefix.push_str(canon_domain);
    prefix.push(':');
    rules
        .granted_permissions()
        .range(prefix.clone()..)
        .take_while(|entry| entry.starts_with(&prefix))
        .any(|entry| {
            !cordis_permissions::is_permission_denied_in_set(rules.denied_permissions(), entry)
        })
}

/// Sentinel-free target-scoped capability check (`<domain>:<scope>`).
pub(crate) fn check_sandbox_scoped_permission(
    state: &OpState,
    domain: &str,
    scope: &str,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    if let Some(sandbox) = state.try_borrow::<JsSandboxState>()
        && !sandbox.checker.check_domain_scope(domain, scope)
    {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: '{domain}:{scope}' is not granted for plugin '{}'",
            sandbox.checker.plugin_id()
        )));
    }
    Ok(())
}

/// Sentinel-free disjunctive target-scoped capability check.
pub(crate) fn check_sandbox_any_scoped_permission(
    state: &OpState,
    checks: &[(&str, &str)],
) -> std::result::Result<(), deno_error::JsErrorBox> {
    if let Some(sandbox) = state.try_borrow::<JsSandboxState>() {
        if checks
            .iter()
            .any(|(domain, scope)| sandbox.checker.check_domain_scope(domain, scope))
        {
            return Ok(());
        }
        let summary = checks
            .iter()
            .map(|(d, s)| format!("{d}:{s}"))
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: none of [{summary}] is granted for plugin '{}'",
            sandbox.checker.plugin_id()
        )));
    }
    Ok(())
}

/// Sentinel-free unscoped domain-level check (`<namespace>:<action>`).
pub(crate) fn check_sandbox_domain_active(
    state: &OpState,
    domain: &str,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    if let Some(sandbox) = state.try_borrow::<JsSandboxState>()
        && !sandbox.checker.is_domain_active(domain)
    {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: '{domain}' is not active for plugin '{}'",
            sandbox.checker.plugin_id()
        )));
    }
    Ok(())
}

/// Sentinel-free continuation check verifying that at least one of `canon_domains`
/// is active either unscoped or via an active scoped grant on the sandbox checker.
pub(crate) fn check_sandbox_any_domain_active(
    state: &OpState,
    canon_domains: &[&str],
) -> std::result::Result<(), deno_error::JsErrorBox> {
    if let Some(sandbox) = state.try_borrow::<JsSandboxState>() {
        if canon_domains
            .iter()
            .any(|domain| checker_has_domain_or_any_scope(&sandbox.checker, domain))
        {
            return Ok(());
        }
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: none of [{}] is active for plugin '{}'",
            canon_domains.join(" | "),
            sandbox.checker.plugin_id()
        )));
    }
    Ok(())
}

pub(crate) fn check_foreign_event_subscribe(
    state: &OpState,
    target: &ForeignEventTarget,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    match target {
        ForeignEventTarget::Scoped(name) | ForeignEventTarget::FrameworkLifecycle(name) => {
            check_sandbox_scoped_permission(state, "event:subscribe", name)
        }
        ForeignEventTarget::FrameworkDispatch => {
            check_sandbox_scoped_permission(state, "event:subscribe", "internal/dispatch")
        }
        ForeignEventTarget::LocalSymbol => check_sandbox_domain_active(state, "event:subscribe"),
    }
}

pub(crate) fn check_foreign_event_emit(
    state: &OpState,
    target: &ForeignEventTarget,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    let Some(sandbox) = state.try_borrow::<JsSandboxState>() else {
        return Ok(());
    };
    match target {
        ForeignEventTarget::Scoped(name) => {
            check_sandbox_scoped_permission(state, "event:emit", name)
        }
        ForeignEventTarget::LocalSymbol => check_sandbox_domain_active(state, "event:emit"),
        ForeignEventTarget::FrameworkDispatch => {
            let denied = sandbox.checker.rules().denied_permissions();
            if cordis_permissions::is_permission_denied_in_set(
                denied,
                "event:emit:internal/dispatch",
            ) || !checker_has_domain_or_any_scope(&sandbox.checker, "event:emit")
            {
                return Err(deno_error::JsErrorBox::generic(format!(
                    "permission denied: 'event:emit:internal/dispatch' is not granted for plugin '{}'",
                    sandbox.checker.plugin_id()
                )));
            }
            Ok(())
        }
        ForeignEventTarget::FrameworkLifecycle(name) => {
            let scoped = format!("event:emit:{name}");
            if cordis_permissions::is_permission_denied_in_set(
                sandbox.checker.rules().denied_permissions(),
                &scoped,
            ) {
                return Err(deno_error::JsErrorBox::generic(format!(
                    "permission denied: '{scoped}' is explicitly denied for plugin '{}'",
                    sandbox.checker.plugin_id()
                )));
            }
            Ok(())
        }
    }
}

pub(crate) fn check_capability_service_permission(
    state: &OpState,
    domain: &str,
    service: &str,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    if service == "cordis.portable.capability" {
        check_sandbox_any_domain_active(state, &[domain])
    } else {
        check_sandbox_scoped_permission(state, domain, service)
    }
}

pub(crate) fn deny_in_sandbox(
    state: &OpState,
    op_name: &str,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    if state.try_borrow::<JsSandboxState>().is_some() {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: {op_name} is forbidden in confined sandbox mode"
        )));
    }
    Ok(())
}

/// Configuration bundle used to launch a confined JS package runtime or [`crate::V8ActorExecutor`].
#[derive(Debug, Clone)]
pub struct JsPackageSandboxConfig {
    /// Root directory of the official JS/TS plugin package (containing `package.json`).
    pub package_root: PathBuf,
    /// Effective host permission policy (`preset`, `allow`, `deny`, etc.).
    pub policy: PermissionPolicyConfig,
    /// Optional persisted lockfile entry for this plugin.
    pub lock_entry: Option<PermissionLockEntry>,
    /// Isolated `data`/`cache`/`tmp` container directories for this plugin.
    pub container_dirs: ContainerDirs,
    /// Host environment variables filtered by `env.read`.
    pub host_env: BTreeMap<String, String>,
}

const SANDBOX_SHIM_JS: &str = r#"
"use strict";
(() => {
  const ops = Deno.core.ops;
  const opEnvGet = ops.op_cordis_env_get;
  const opFsReadText = ops.op_cordis_fs_read_text;
  const opFsWriteText = ops.op_cordis_fs_write_text;
  const opNetCheckConnect = ops.op_cordis_net_check_connect;

  const ObjectCreate = Object.create;
  const ObjectFreeze = Object.freeze;
  const ObjectKeys = Object.keys;
  const ObjectDefineProperty = Object.defineProperty;
  const StringCtor = String;
  const ErrorCtor = Error;
  const TypeErrorCtor = TypeError;
  const NumberCtor = Number;
  const NumberIsInteger = Number.isInteger;
  const uncurry = Function.prototype.bind.bind(Function.prototype.call);
  const strToLowerCase = uncurry(String.prototype.toLowerCase);
  const strIncludes = uncurry(String.prototype.includes);
  const strStartsWith = uncurry(String.prototype.startsWith);
  const strIndexOf = uncurry(String.prototype.indexOf);
  const strLastIndexOf = uncurry(String.prototype.lastIndexOf);
  const strSlice = uncurry(String.prototype.slice);
  const reExec = uncurry(RegExp.prototype.exec);
  const SAFE_REQUEST_INIT_KEYS = ObjectFreeze([
    "method",
    "headers",
    "body",
    "signal",
    "mode",
    "credentials",
    "cache",
    "referrer",
    "referrerPolicy",
    "integrity",
    "keepalive",
  ]);

  const urlRe = /^(https?):\/\/([^\/?#\\]+)(?:[\/?#\\]|$)/i;
  const portRe = /^[1-9]\d{0,4}$/;
  const canonicalIpv4Re = /^(?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d{0,2})$/;
  const allNumericHostRe = /^(?:(?:0x[0-9a-f]+|0[0-7]+|\d+)\.)*(?:0x[0-9a-f]+|0[0-7]+|\d+)$/i;

  const isReservedProxyProp = (prop) =>
    prop === "then"
    || prop === "toJSON"
    || prop === "toString"
    || prop === "valueOf"
    || prop === "constructor"
    || prop === "hasOwnProperty"
    || prop === "__proto__"
    || prop === "isPrototypeOf"
    || prop === "propertyIsEnumerable"
    || prop === "toLocaleString";

  // Fail-closed process.env proxy backed by op_cordis_env_get
  const envProxy = new Proxy(ObjectFreeze({}), {
    get(_target, prop) {
      if (typeof prop !== "string" || isReservedProxyProp(prop)) return undefined;
      const val = opEnvGet(prop);
      return val === null ? undefined : val;
    },
    has(_target, prop) {
      if (typeof prop !== "string" || isReservedProxyProp(prop)) return false;
      try {
        return opEnvGet(prop) !== null;
      } catch {
        return false;
      }
    }
  });
  ObjectDefineProperty(globalThis, "process", {
    value: ObjectFreeze({ env: envProxy }),
    writable: false,
    configurable: false,
    enumerable: true,
  });

  // Scoped filesystem shim backed by op_cordis_fs_read_text / op_cordis_fs_write_text
  ObjectDefineProperty(globalThis, "cordisFs", {
    value: ObjectFreeze({
      readTextFile(path) {
        return opFsReadText(StringCtor(path));
      },
      writeTextFile(path, content) {
        return opFsWriteText(StringCtor(path), StringCtor(content));
      }
    }),
    writable: false,
    configurable: false,
    enumerable: true,
  });

  // Fail-closed fetch guard enforcing host allowlist + SSRF private/metadata IP blocking
  const nativeFetch = typeof globalThis.fetch === "function" ? globalThis.fetch : null;
  const cordisGuardedFetch = async function cordisGuardedFetch(input, init) {
    const rawUrl = typeof input === "string" ? input : StringCtor(input?.url ?? input);
    const match = reExec(urlRe, rawUrl);
    if (!match) {
      throw new ErrorCtor(`permission denied: unsupported URL scheme in fetch('${rawUrl}')`);
    }
    const scheme = strToLowerCase(match[1]);
    const authority = match[2];
    if (strIncludes(authority, "@")) {
      throw new ErrorCtor(`permission denied: userinfo not allowed in fetch('${rawUrl}')`);
    }
    const defaultPort = scheme === "https" ? "443" : "80";
    let host = authority;
    let port = defaultPort;
    if (strStartsWith(authority, "[")) {
      const end = strIndexOf(authority, "]");
      if (end <= 1) {
        throw new ErrorCtor(`permission denied: malformed IPv6 authority in fetch('${rawUrl}')`);
      }
      host = strSlice(authority, 1, end);
      if (!strIncludes(host, ":")) {
        throw new ErrorCtor(`permission denied: non-IPv6 bracketed host '${host}' in fetch`);
      }
      if (authority[end + 1] === ":") port = strSlice(authority, end + 2);
      else if (end + 1 !== authority.length) {
        throw new ErrorCtor(`permission denied: trailing garbage in authority '${authority}'`);
      }
    } else if (strIncludes(authority, ":")) {
      const idx = strLastIndexOf(authority, ":");
      host = strSlice(authority, 0, idx);
      port = strSlice(authority, idx + 1);
    }
    if (reExec(portRe, port) === null) {
      throw new ErrorCtor(`permission denied: invalid port '${port}' in fetch('${rawUrl}')`);
    }
    const portNum = NumberCtor(port);
    if (!NumberIsInteger(portNum) || portNum < 1 || portNum > 65535) {
      throw new ErrorCtor(`permission denied: invalid port '${port}' in fetch('${rawUrl}')`);
    }
    if (reExec(allNumericHostRe, host) !== null && reExec(canonicalIpv4Re, host) === null) {
      throw new ErrorCtor(`permission denied: non-standard numeric host '${host}' in fetch`);
    }
    const isIpv6 = strIncludes(host, ":");
    const isLiteralIp = isIpv6 || reExec(canonicalIpv4Re, host) !== null;
    const hostPort = isIpv6 ? `[${host}]:${port}` : `${host}:${port}`;
    opNetCheckConnect(scheme, hostPort);
    if (nativeFetch !== null) {
      if (!isLiteralIp) {
        throw new TypeErrorCtor(
          "cordis permission denied: hostname fetch requires a pinned-IP host transport (unpinned nativeFetch disabled to prevent DNS rebinding)"
        );
      }
      const safeInit = ObjectCreate(null);
      if (input !== null && input !== undefined && typeof input === "object") {
        for (let i = 0; i < SAFE_REQUEST_INIT_KEYS.length; i++) {
          const key = SAFE_REQUEST_INIT_KEYS[i];
          const val = input[key];
          if (val !== undefined) {
            safeInit[key] = val;
          }
        }
      }
      if (init !== null && init !== undefined && typeof init === "object") {
        const keys = ObjectKeys(init);
        for (let i = 0; i < keys.length; i++) {
          const key = keys[i];
          if (key === "redirect" || key === "__proto__") continue;
          safeInit[key] = init[key];
        }
      }
      safeInit.redirect = "manual";
      return nativeFetch(rawUrl, safeInit);
    }
    throw new ErrorCtor(
      `fetch transport is not available in minimal confined profile (permission check passed for ${hostPort})`
    );
  };
  ObjectDefineProperty(globalThis, "fetch", {
    value: ObjectFreeze(cordisGuardedFetch),
    writable: false,
    configurable: false,
    enumerable: true,
  });

  // Hide raw Deno.core.ops, __bootstrap, and internal Cordis host bridges from untrusted guest code.
  for (const internalGlobal of ["Deno", "__bootstrap", "__cordisCore", "__cordisOps"]) {
    try {
      delete globalThis[internalGlobal];
    } catch {
      // Verified below.
    }
  }
  if (
    "Deno" in globalThis
    || "__bootstrap" in globalThis
    || "__cordisCore" in globalThis
    || "__cordisOps" in globalThis
  ) {
    throw new ErrorCtor(
      "sandbox initialization failed: internal host globals remain exposed on globalThis"
    );
  }
})();
"#;

/// Compiles permissions from an official JS/TS plugin directory and constructs a confined
/// [`JsRuntime`] with `CompatibilityModuleLoader` root guard, V8 ops enforcement, and
/// `process.env` / `cordisFs` / `fetch` sandbox shims.
pub fn compatibility_runtime_for_package(
    package_root: PathBuf,
    policy: &PermissionPolicyConfig,
    lock_entry: Option<&PermissionLockEntry>,
    container_dirs: ContainerDirs,
    host_env: BTreeMap<String, String>,
) -> Result<(JsRuntime, Arc<PermissionChecker>)> {
    let pkg_dir = cordis_bundle::ConfinedDir::open_root(&package_root)
        .with_context(|| format!("open confined package root {}", package_root.display()))?;
    let package_root = pkg_dir.root().to_path_buf();
    let loaded = load_js_package_entitlements(&package_root)?;
    cordis_bundle::safe_fs::ensure_private_dir(&container_dirs.data_dir)
        .map_err(|e| anyhow!("failed to create plugin data dir: {e}"))?;
    cordis_bundle::safe_fs::ensure_private_dir(&container_dirs.cache_dir)
        .map_err(|e| anyhow!("failed to create plugin cache dir: {e}"))?;
    cordis_bundle::safe_fs::ensure_private_dir(&container_dirs.tmp_dir)
        .map_err(|e| anyhow!("failed to create plugin tmp dir: {e}"))?;
    let grant = PermissionGrant::compile(
        &loaded.plugin_id,
        &loaded.permissions,
        lock_entry,
        policy,
        Some(container_dirs),
    )
    .map_err(|e| anyhow!("permission compilation failed: {e}"))?;
    let checker = Arc::new(PermissionChecker::new(grant));

    let mut runtime =
        crate::compatibility_runtime_confined(Arc::clone(&checker), package_root.clone());
    runtime.op_state().borrow_mut().put(JsSandboxState {
        checker: Arc::clone(&checker),
        package_root,
        host_env,
    });
    // Pre-load and evaluate `cordis:internal-bridge` while `Deno.core` is still
    // present, before `SANDBOX_SHIM_JS` strips `Deno` and `__bootstrap`.
    futures::executor::block_on(async {
        let bridge_spec =
            deno_core::ModuleSpecifier::parse(crate::v8_host::INTERNAL_BRIDGE_SPECIFIER)
                .map_err(|e| anyhow!("invalid internal bridge specifier: {e}"))?;
        let bridge_mod_id = crate::v8_host::load_host_wrapper_es_module(
            &mut runtime,
            &bridge_spec,
            crate::v8_host::INTERNAL_BRIDGE_SOURCE.to_owned(),
        )
        .await
        .map_err(|e| anyhow!("failed to preload cordis:internal-bridge: {e}"))?;
        let bridge_eval = runtime.mod_evaluate(bridge_mod_id);
        runtime
            .run_event_loop(Default::default())
            .await
            .map_err(|e| anyhow!("failed to drive event loop for cordis:internal-bridge: {e}"))?;
        bridge_eval
            .await
            .map_err(|e| anyhow!("failed to evaluate cordis:internal-bridge: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    runtime
        .execute_script("<cordis:sandbox-shim>", SANDBOX_SHIM_JS)
        .map_err(|e| anyhow!("failed to install JS sandbox shim: {e}"))?;
    Ok((runtime, checker))
}

#[op2]
#[string]
pub(crate) fn op_cordis_fs_read_text(
    state: &mut OpState,
    #[string] path: String,
) -> std::result::Result<String, deno_error::JsErrorBox> {
    let Some(sandbox) = state.try_borrow::<JsSandboxState>() else {
        return Err(deno_error::JsErrorBox::generic(
            "permission denied: sandbox permission context not configured",
        ));
    };
    let req_path = Path::new(&path);
    if !req_path.is_absolute() {
        return Err(deno_error::JsErrorBox::generic(
            "permission denied: fs read requires an absolute path",
        ));
    }
    let checked = sandbox
        .checker
        .check_fs_path(req_path, cordis_permissions::FsAccessMode::Read)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
    cordis_bundle::safe_fs::read_confined_target_utf8_bounded(
        &checked.matched_root,
        &checked.resolved,
        MAX_JS_FS_BYTES as u64,
    )
    .map_err(|e| deno_error::JsErrorBox::generic(format!("fs read failed: {e}")))
}

#[op2(fast)]
pub(crate) fn op_cordis_fs_write_text(
    state: &mut OpState,
    #[string] path: String,
    #[string] content: String,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    let Some(sandbox) = state.try_borrow::<JsSandboxState>() else {
        return Err(deno_error::JsErrorBox::generic(
            "permission denied: sandbox permission context not configured",
        ));
    };
    if content.len() > MAX_JS_FS_BYTES {
        return Err(deno_error::JsErrorBox::generic(format!(
            "fs write failed: payload size {} exceeds limit of {MAX_JS_FS_BYTES} bytes",
            content.len()
        )));
    }
    let req_path = Path::new(&path);
    if !req_path.is_absolute() {
        return Err(deno_error::JsErrorBox::generic(
            "permission denied: fs write requires an absolute path",
        ));
    }
    let checked = sandbox
        .checker
        .check_fs_path(req_path, cordis_permissions::FsAccessMode::Write)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
    if cordis_permissions::confined_path_equal(&checked.resolved, &checked.matched_root)
        && checked
            .matched_root
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir())
    {
        return Err(deno_error::JsErrorBox::generic(
            "fs write failed: cannot overwrite allowed root directory",
        ));
    }
    cordis_bundle::safe_fs::write_confined_target(
        &checked.matched_root,
        &checked.resolved,
        content.as_bytes(),
        0o600,
    )
    .map(|_| ())
    .map_err(|e| deno_error::JsErrorBox::generic(format!("fs write failed: {e}")))
}

#[op2]
#[string]
pub(crate) fn op_cordis_env_get(
    state: &mut OpState,
    #[string] key: String,
) -> std::result::Result<Option<String>, deno_error::JsErrorBox> {
    let Some(sandbox) = state.try_borrow::<JsSandboxState>() else {
        return Err(deno_error::JsErrorBox::generic(
            "permission denied: sandbox permission context not configured",
        ));
    };
    sandbox
        .checker
        .check_env_var(&key)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
    Ok(sandbox.host_env.get(&key).cloned())
}

fn validate_and_check_net_connect_policy(
    checker: &PermissionChecker,
    scheme: &str,
    host_port: &str,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    let scheme_lower = scheme.trim().to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: unsupported URL scheme '{scheme}'"
        )));
    }
    if scheme_lower == "http" && checker.grant().denied_permissions().contains("net:http") {
        return Err(deno_error::JsErrorBox::generic(
            "permission denied: plaintext net:http is explicitly denied",
        ));
    }
    // Validate authority, port, and host strictly on the Rust side (never trust JS shim alone).
    let trimmed = host_port.trim();
    if trimmed.is_empty()
        || trimmed.contains('@')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: invalid authority '{host_port}'"
        )));
    }
    let (bare_host, port_str) = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return Err(deno_error::JsErrorBox::generic(format!(
                "permission denied: malformed bracketed host '{host_port}'"
            )));
        };
        if !inside.contains(':') || (!after.is_empty() && !after.starts_with(':')) {
            return Err(deno_error::JsErrorBox::generic(format!(
                "permission denied: invalid bracketed IPv6 authority '{host_port}'"
            )));
        }
        (inside, after.strip_prefix(':'))
    } else if trimmed.matches(':').count() > 1 {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: unbracketed IPv6 authority '{host_port}' is invalid"
        )));
    } else if let Some((h, p)) = trimmed.rsplit_once(':') {
        (h, Some(p))
    } else {
        (trimmed, None)
    };
    if let Some(p) = port_str
        && (p.is_empty()
            || !p.chars().all(|c| c.is_ascii_digit())
            || p.parse::<u16>().ok().is_none_or(|n| n == 0))
    {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: invalid port '{p}' in '{host_port}'"
        )));
    }
    let normalized_host = bare_host.trim().trim_end_matches('.');
    if normalized_host.is_empty() {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: empty host in '{host_port}'"
        )));
    }
    // Only allow `%` as an RFC 6874 zone identifier on valid IPv6 literals.
    let literal_candidate = if let Some((base, zone)) = normalized_host.split_once('%') {
        if base.parse::<std::net::Ipv6Addr>().is_err()
            || zone.is_empty()
            || !zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(deno_error::JsErrorBox::generic(format!(
                "permission denied: invalid IPv6 zone identifier or percent encoding in host '{bare_host}'"
            )));
        }
        base
    } else {
        normalized_host
    };
    let host_lower = normalized_host.to_ascii_lowercase();
    if !checker.grant().allow_private_net()
        && (host_lower == "localhost"
            || host_lower.ends_with(".localhost")
            || host_lower.ends_with(".local")
            || host_lower.ends_with(".internal"))
    {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: private/local hostname '{bare_host}' is blocked"
        )));
    }
    // Reject shorthand / hex / octal numeric IPv4 forms (e.g. `127.1`, `0x7f.0.0.1`, `0177.0.0.1`).
    let is_all_numeric_labels = normalized_host.split('.').all(|lbl| {
        !lbl.is_empty()
            && (lbl.chars().all(|c| c.is_ascii_digit())
                || lbl
                    .strip_prefix("0x")
                    .or_else(|| lbl.strip_prefix("0X"))
                    .is_some_and(|hex| {
                        !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())
                    }))
    });
    if is_all_numeric_labels && literal_candidate.parse::<std::net::Ipv4Addr>().is_err() {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: non-standard numeric host '{bare_host}' is blocked"
        )));
    }
    let is_https = scheme_lower == "https";
    let host_ip = literal_candidate.parse::<IpAddr>().ok();
    let mut target = cordis_permissions::NetConnectTarget::new(trimmed);
    target.is_https = Some(is_https);
    target.resolved_ip = host_ip;
    checker
        .check_net_connect(target)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
    Ok(())
}

/// Non-blocking synchronous policy and literal-IP SSRF check (never performs blocking DNS I/O).
#[op2(fast)]
pub(crate) fn op_cordis_net_check_connect(
    state: &mut OpState,
    #[string] scheme: String,
    #[string] host_port: String,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    let Some(sandbox) = state.try_borrow::<JsSandboxState>() else {
        return Err(deno_error::JsErrorBox::generic(
            "permission denied: sandbox permission context not configured",
        ));
    };
    validate_and_check_net_connect_policy(&sandbox.checker, &scheme, &host_port)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_event_target_classification_and_malformed_key_rejection_table() {
        struct KeyCase {
            name: &'static str,
            encoded: &'static str,
            expected: Option<ForeignEventTarget>,
        }
        let cases = [
            KeyCase {
                name: "string_scoped",
                encoded: "string/\"orders.created\"",
                expected: Some(ForeignEventTarget::Scoped("orders.created".into())),
            },
            KeyCase {
                name: "registered_symbol_scoped",
                encoded: "registered/\"shared.hook\"",
                expected: Some(ForeignEventTarget::Scoped("shared.hook".into())),
            },
            KeyCase {
                name: "local_symbol_positive",
                encoded: "symbol/42",
                expected: Some(ForeignEventTarget::LocalSymbol),
            },
            KeyCase {
                name: "framework_dispatch",
                encoded: "string/\"internal/dispatch\"",
                expected: Some(ForeignEventTarget::FrameworkDispatch),
            },
            KeyCase {
                name: "framework_lifecycle_plugin",
                encoded: "string/\"internal/plugin\"",
                expected: Some(ForeignEventTarget::FrameworkLifecycle(
                    "internal/plugin".into(),
                )),
            },
            KeyCase {
                name: "local_symbol_zero_rejected",
                encoded: "symbol/0",
                expected: None,
            },
            KeyCase {
                name: "local_symbol_non_digit_rejected",
                encoded: "symbol/12x",
                expected: None,
            },
            KeyCase {
                name: "bare_unprefixed_rejected",
                encoded: "orders.created",
                expected: None,
            },
            KeyCase {
                name: "non_string_json_rejected",
                encoded: "string/123",
                expected: None,
            },
        ];
        for case in cases {
            let actual = ForeignEventTarget::parse(case.encoded).ok();
            assert_eq!(actual, case.expected, "case={}", case.name);
        }
    }

    #[test]
    fn sandbox_scoped_domain_event_and_companion_manifest_contracts_hold() {
        #[cfg(not(miri))]
        let _fd_guard = crate::test_harness::FdLeakGuard::capture("sync_fd_test");
        use cordis_permissions::{
            PermissionPolicyInterner, PermissionPreset, SharedPermissionRules,
            UncompiledPermissionRules,
        };
        use std::collections::BTreeSet;

        assert_eq!(
            ForeignEventTarget::Scoped("orders.created".into()).permission_scope(),
            Some("orders.created".into())
        );
        assert_eq!(
            ForeignEventTarget::FrameworkLifecycle("internal/plugin".into()).permission_scope(),
            Some("internal/plugin".into())
        );
        assert_eq!(
            ForeignEventTarget::FrameworkDispatch.permission_scope(),
            Some("internal/dispatch".into())
        );
        assert_eq!(ForeignEventTarget::LocalSymbol.permission_scope(), None);

        let make_state = |granted: &[&str], denied: &[&str]| -> OpState {
            let rules = SharedPermissionRules::compile(UncompiledPermissionRules {
                preset: PermissionPreset::Restricted,
                granted_permissions: granted.iter().map(|s| (*s).to_owned()).collect(),
                denied_permissions: denied.iter().map(|s| (*s).to_owned()).collect(),
                ..Default::default()
            })
            .expect("compile rules");
            let interner = PermissionPolicyInterner::default();
            let slot = Arc::new(interner).intern(rules);
            let grant = PermissionGrant::from_slot("org.example.sandbox", None, slot);
            let checker = Arc::new(PermissionChecker::new(grant));
            let mut state = OpState::new(None);
            state.put(JsSandboxState {
                checker,
                package_root: std::env::temp_dir(),
                host_env: BTreeMap::new(),
            });
            state
        };

        // Unconfined OpState permits all checks except op_cordis_net_check_connect / fs ops.
        let unconfined = OpState::new(None);
        assert!(deny_in_sandbox(&unconfined, "op_loader").is_ok());
        assert!(check_sandbox_scoped_permission(&unconfined, "service:call", "db").is_ok());
        assert!(
            check_sandbox_any_scoped_permission(&unconfined, &[("service:call", "db")]).is_ok()
        );
        assert!(check_sandbox_domain_active(&unconfined, "event:emit").is_ok());
        assert!(check_sandbox_any_domain_active(&unconfined, &["event:emit"]).is_ok());
        assert!(
            check_foreign_event_emit(&unconfined, &ForeignEventTarget::FrameworkDispatch).is_ok()
        );

        let scoped_state = make_state(
            &[
                "event:emit:orders.created",
                "event:subscribe:orders.created",
                "service:call:db.main",
            ],
            &["event:emit:internal/plugin", "service:provide"],
        );
        assert!(deny_in_sandbox(&scoped_state, "op_loader").is_err());
        assert!(check_sandbox_scoped_permission(&scoped_state, "service:call", "db.main").is_ok());
        assert!(
            check_sandbox_scoped_permission(&scoped_state, "service:call", "db.other").is_err()
        );
        assert!(
            check_sandbox_any_scoped_permission(
                &scoped_state,
                &[("service:call", "db.other"), ("service:call", "db.main")],
            )
            .is_ok()
        );
        assert!(
            check_sandbox_any_scoped_permission(
                &scoped_state,
                &[("service:call", "db.other"), ("service:provide", "db.main")],
            )
            .is_err()
        );
        assert!(check_sandbox_domain_active(&scoped_state, "event:emit").is_err());
        assert!(check_sandbox_any_domain_active(&scoped_state, &["service:call"]).is_ok());
        assert!(
            check_sandbox_any_domain_active(&scoped_state, &["service:provide", "fs:read"])
                .is_err()
        );
        assert!(
            check_capability_service_permission(
                &scoped_state,
                "service:call",
                "cordis.portable.capability"
            )
            .is_ok()
        );
        assert!(
            check_capability_service_permission(&scoped_state, "service:call", "db.main").is_ok()
        );

        assert_eq!(
            ForeignEventTarget::parse("symbol/42").unwrap(),
            ForeignEventTarget::LocalSymbol
        );
        for bad in ["symbol/", "symbol/0", "symbol/+1", "symbol/-1", "symbol/1a"] {
            assert!(ForeignEventTarget::parse(bad).is_err(), "{bad}");
        }

        // Subscribe & emit checks across Scoped, LocalSymbol, FrameworkDispatch, FrameworkLifecycle.
        assert!(
            check_foreign_event_subscribe(
                &scoped_state,
                &ForeignEventTarget::Scoped("orders.created".into()),
            )
            .is_ok()
        );
        assert!(
            check_foreign_event_subscribe(&scoped_state, &ForeignEventTarget::FrameworkDispatch)
                .is_err()
        );
        assert!(
            check_foreign_event_subscribe(&scoped_state, &ForeignEventTarget::LocalSymbol).is_err()
        );
        assert!(
            check_foreign_event_emit(
                &scoped_state,
                &ForeignEventTarget::Scoped("orders.created".into()),
            )
            .is_ok()
        );
        assert!(check_foreign_event_emit(&scoped_state, &ForeignEventTarget::LocalSymbol).is_err());
        assert!(
            check_foreign_event_emit(&scoped_state, &ForeignEventTarget::FrameworkDispatch).is_ok()
        );
        assert!(
            check_foreign_event_emit(
                &scoped_state,
                &ForeignEventTarget::FrameworkLifecycle("internal/plugin".into()),
            )
            .is_err()
        );
        assert!(
            check_foreign_event_emit(
                &scoped_state,
                &ForeignEventTarget::FrameworkLifecycle("internal/runtime".into()),
            )
            .is_ok()
        );

        let dispatch_denied = make_state(
            &["event:emit:orders.created"],
            &["event:emit:internal/dispatch"],
        );
        assert!(
            check_foreign_event_emit(&dispatch_denied, &ForeignEventTarget::FrameworkDispatch)
                .is_err()
        );

        // Companion manifest discovery, mismatch rejection, and missing manifest rejection.
        let dir = std::env::temp_dir().join(format!(
            "cordis-js-perm-manifest-{:016x}",
            getrandom::u64().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_js_package_entitlements(&dir).is_err());

        std::fs::write(
            dir.join("cordis.plugin.json"),
            r#"{"plugin_id":"org.example.comp","version":"1.2.0","locales":"locales","permissions":{"schema_version":1}}"#,
        )
        .unwrap();
        let comp = load_js_package_entitlements(&dir).expect("companion-only loads");
        assert_eq!(comp.plugin_id, "org.example.comp");
        assert_eq!(comp.locales.as_deref(), Some("locales"));

        std::fs::write(dir.join("package.json"), r#"{"name":"@other/pkg"}"#).unwrap();
        let mismatch = load_js_package_entitlements(&dir).unwrap_err();
        assert!(
            mismatch.to_string().contains("does not match"),
            "{mismatch:#}"
        );

        std::fs::remove_file(dir.join("cordis.plugin.json")).unwrap();
        let fallback = load_js_package_entitlements(&dir).expect("package.json fallback");
        assert_eq!(fallback.plugin_id, "other.pkg");
        assert_eq!(BTreeSet::<String>::new().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);

        // Capability service permission routing (`cordis.portable.capability` domain-active
        // vs scoped service names) and hex-label numeric IPv4 SSRF boundary checks.
        let cap_state = make_state(&["service:call:orders.svc"], &[]);
        assert!(
            check_capability_service_permission(
                &cap_state,
                "service:call",
                "cordis.portable.capability"
            )
            .is_ok()
        );
        assert!(
            check_capability_service_permission(&cap_state, "service:call", "orders.svc").is_ok()
        );
        assert!(
            check_capability_service_permission(&cap_state, "service:call", "other.svc").is_err()
        );
        assert!(
            check_capability_service_permission(
                &cap_state,
                "service:provide",
                "cordis.portable.capability"
            )
            .is_err()
        );

        let net_policy = PermissionPolicyConfig {
            preset: PermissionPreset::Restricted,
            allow: ["net:https".to_owned()].into_iter().collect(),
            allow_hosts: [
                "0x7f.0.0.1:443".to_owned(),
                "0x.0.0.example:443".to_owned(),
                "0xzz.0.0.example:443".to_owned(),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let net_grant = PermissionGrant::compile(
            "org.example.hexhost",
            &PermissionEntitlements::default(),
            None,
            &net_policy,
            None,
        )
        .expect("compile net policy");
        let net_checker = PermissionChecker::new(net_grant);
        let hex_err =
            validate_and_check_net_connect_policy(&net_checker, "https", "0x7f.0.0.1:443")
                .expect_err("hex IPv4 alias must be blocked even if listed in allow_hosts");
        assert!(
            hex_err
                .to_string()
                .contains("non-standard numeric host '0x7f.0.0.1' is blocked"),
            "{hex_err}"
        );
        assert!(
            validate_and_check_net_connect_policy(&net_checker, "https", "0x.0.0.example:443")
                .is_ok(),
            "bare `0x` label with zero hex digits is an ordinary DNS label, not hex IPv4"
        );
        assert!(
            validate_and_check_net_connect_policy(&net_checker, "https", "0xzz.0.0.example:443")
                .is_ok(),
            "non-hexdigit `0xzz` label is an ordinary DNS label, not hex IPv4"
        );
    }
}
