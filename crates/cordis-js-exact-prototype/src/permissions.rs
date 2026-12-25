//! Official JS/TS `package.json` permission auto-assembly and V8 runtime ops enforcement.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use cordis_permissions::{
    PermissionChecker, PermissionGrant, PermissionLockEntry, PermissionPolicyConfig,
};
use cordis_plugin_abi::v1::{PermissionEntitlements, validate_plugin_id};
use cordis_plugin_sdk::permissions::ContainerDirs;
use deno_core::{JsRuntime, OpState, op2};
use serde::Deserialize;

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
struct OfficialPackageCordisSection {
    #[serde(default)]
    plugin_id: Option<String>,
    #[serde(default)]
    locales: Option<String>,
    #[serde(default)]
    permissions: Option<PermissionEntitlements>,
}

#[derive(Debug, Deserialize)]
struct CompanionManifestJson {
    plugin_id: String,
    #[serde(default)]
    locales: Option<String>,
    #[serde(default)]
    permissions: PermissionEntitlements,
}

const MAX_JS_MANIFEST_BYTES: usize = 2 * 1024 * 1024;

fn read_confined_manifest_file(canonical_root: &Path, path: &Path) -> Result<String> {
    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("canonicalize manifest {}", path.display()))?;
    if !canonical.starts_with(canonical_root) {
        return Err(anyhow!(
            "manifest path '{}' escapes package root '{}'",
            path.display(),
            canonical_root.display()
        ));
    }
    #[cfg(unix)]
    let file = open_confined_file_unix(canonical_root, &canonical, false)
        .with_context(|| format!("open {}", path.display()))?;
    #[cfg(not(unix))]
    let file = open_confined_file_non_unix(canonical_root, &canonical, false)
        .with_context(|| format!("open {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?;
    if !meta.is_file() {
        return Err(anyhow!("manifest '{}' is not a regular file", path.display()));
    }
    if meta.len() > MAX_JS_MANIFEST_BYTES as u64 {
        return Err(anyhow!(
            "manifest '{}' exceeds size limit of {MAX_JS_MANIFEST_BYTES} bytes",
            path.display()
        ));
    }
    use std::io::Read;
    let mut buf = Vec::new();
    file.take((MAX_JS_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .with_context(|| format!("read {}", path.display()))?;
    if buf.len() > MAX_JS_MANIFEST_BYTES {
        return Err(anyhow!(
            "manifest '{}' exceeds size limit of {MAX_JS_MANIFEST_BYTES} bytes",
            path.display()
        ));
    }
    String::from_utf8(buf).with_context(|| format!("invalid UTF-8 in {}", path.display()))
}

/// Discovers and validates permissions for an official Cordis JS/TS plugin package.
///
/// Precedence:
/// 1. `package.json` -> `cordis.permissions` (official Cordis JS/TS package convention).
/// 2. Companion `cordis.plugin.json` in `package_root`.
/// 3. Empty restricted entitlements (fail-closed) if `package.json` exists without permissions.
pub fn load_js_package_entitlements(package_root: &Path) -> Result<JsPackageEntitlements> {
    let canonical_root = std::fs::canonicalize(package_root)
        .with_context(|| format!("canonicalize package root {}", package_root.display()))?;
    let pkg_json_path = canonical_root.join("package.json");
    let companion_path = canonical_root.join("cordis.plugin.json");

    if pkg_json_path.symlink_metadata().is_ok() {
        let raw = read_confined_manifest_file(&canonical_root, &pkg_json_path)?;
        let pkg: OfficialPackageJson = serde_json::from_str(&raw)
            .with_context(|| format!("parse {}", pkg_json_path.display()))?;

        let cordis_plugin_id = pkg.cordis.as_ref().and_then(|c| c.plugin_id.clone());
        let cordis_locales = pkg.cordis.as_ref().and_then(|c| c.locales.clone());
        if let Some(ref loc) = cordis_locales {
            validate_safe_locales_dir(&canonical_root, loc)?;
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

        if companion_path.symlink_metadata().is_ok() {
            let companion = load_companion_manifest(&canonical_root, &companion_path)?;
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

    if companion_path.symlink_metadata().is_ok() {
        return load_companion_manifest(&canonical_root, &companion_path);
    }

    Err(anyhow!(
        "no package.json or cordis.plugin.json found in {}",
        package_root.display()
    ))
}

fn load_companion_manifest(canonical_root: &Path, path: &Path) -> Result<JsPackageEntitlements> {
    let raw = read_confined_manifest_file(canonical_root, path)?;
    let m: CompanionManifestJson =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    validate_plugin_id(&m.plugin_id).map_err(|e| anyhow!("invalid plugin_id: {e}"))?;
    if let Some(ref loc) = m.locales {
        validate_safe_locales_dir(canonical_root, loc)?;
    }
    m.permissions
        .validate(&m.plugin_id)
        .map_err(|e| anyhow!("invalid companion permissions: {e}"))?;
    Ok(JsPackageEntitlements {
        plugin_id: m.plugin_id,
        locales: m.locales,
        permissions: m.permissions,
    })
}

fn validate_safe_locales_dir(canonical_root: &Path, locales: &str) -> Result<()> {
    use std::path::Component;
    if locales.is_empty()
        || locales.contains('\0')
        || locales.contains('\\')
        || Path::new(locales).is_absolute()
        || !Path::new(locales)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(anyhow!(
            "invalid locales directory '{locales}': must be a relative path inside the package root"
        ));
    }
    let joined = canonical_root.join(locales);
    if joined.exists() || joined.symlink_metadata().is_ok() {
        let canonical = std::fs::canonicalize(&joined)
            .with_context(|| format!("canonicalize locales directory '{}'", joined.display()))?;
        if !canonical.starts_with(canonical_root) {
            return Err(anyhow!(
                "locales directory '{locales}' escapes package root via symlink"
            ));
        }
    }
    Ok(())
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

pub(crate) fn check_sandbox_permission(
    state: &OpState,
    perm: &str,
) -> std::result::Result<(), deno_error::JsErrorBox> {
    if let Some(sandbox) = state.try_borrow::<JsSandboxState>() {
        sandbox
            .checker
            .check_permission(perm)
            .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
    }
    Ok(())
}

pub(crate) fn check_sandbox_any_permission(
    state: &OpState,
    perms: &[&str],
) -> std::result::Result<(), deno_error::JsErrorBox> {
    if let Some(sandbox) = state.try_borrow::<JsSandboxState>() {
        let mut last_err = None;
        for perm in perms {
            match sandbox.checker.check_permission(perm) {
                Ok(()) => return Ok(()),
                Err(e) => last_err = Some(e),
            }
        }
        if let Some(e) = last_err {
            return Err(deno_error::JsErrorBox::generic(format!(
                "permission denied: {e}"
            )));
        }
    }
    Ok(())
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

const MAX_JS_FS_BYTES: usize = 16 * 1024 * 1024;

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
    let package_root = cordis_permissions::normalize_confined_path(
        &std::fs::canonicalize(&package_root)
            .with_context(|| format!("canonicalize package root {}", package_root.display()))?,
    );
    let loaded = load_js_package_entitlements(&package_root)?;
    let grant = PermissionGrant::compile(
        &loaded.plugin_id,
        &loaded.permissions,
        lock_entry,
        policy,
        container_dirs.clone(),
    )
    .map_err(|e| anyhow!("permission compilation failed: {e}"))?;
    std::fs::create_dir_all(&container_dirs.data_dir)
        .map_err(|e| anyhow!("failed to create plugin data dir: {e}"))?;
    std::fs::create_dir_all(&container_dirs.cache_dir)
        .map_err(|e| anyhow!("failed to create plugin cache dir: {e}"))?;
    std::fs::create_dir_all(&container_dirs.tmp_dir)
        .map_err(|e| anyhow!("failed to create plugin tmp dir: {e}"))?;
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
        let bridge_spec = deno_core::ModuleSpecifier::parse(
            crate::v8_host::INTERNAL_BRIDGE_SPECIFIER,
        )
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

fn resolve_root_for_match(root: &Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(root) {
        return Some(cordis_permissions::normalize_confined_path(&canon));
    }
    let mut missing = Vec::new();
    let mut cur = root;
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut out = cordis_permissions::normalize_confined_path(&canon);
            for comp in missing.into_iter().rev() {
                out.push(comp);
            }
            return Some(out);
        }
        let name = cur.file_name()?.to_os_string();
        missing.push(name);
        cur = cur.parent()?;
    }
}

fn find_matched_fs_root(
    checker: &PermissionChecker,
    canonical_target: &Path,
    write: bool,
) -> Option<PathBuf> {
    let grant = checker.grant();
    for root in [
        &grant.container_dirs.data_dir,
        &grant.container_dirs.cache_dir,
        &grant.container_dirs.tmp_dir,
    ] {
        let Some(canon_root) = resolve_root_for_match(root) else {
            continue;
        };
        if cordis_permissions::confined_path_starts_with(canonical_target, &canon_root) {
            return Some(canon_root);
        }
    }
    let extra_roots = if write {
        &grant.granted_write_paths
    } else {
        &grant.granted_paths
    };
    for root in extra_roots {
        let Some(canon_root) = resolve_root_for_match(root) else {
            continue;
        };
        if cordis_permissions::confined_path_starts_with(canonical_target, &canon_root) {
            return Some(canon_root);
        }
    }
    None
}

#[cfg(unix)]
pub(crate) fn open_confined_file_unix(
    canonical_root: &Path,
    canonical_target: &Path,
    write: bool,
) -> std::io::Result<std::fs::File> {
    use std::ffi::{CString, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Component;

    fn to_cstr(s: &OsStr) -> std::io::Result<CString> {
        CString::new(s.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in path")
        })
    }

    let rel = canonical_target.strip_prefix(canonical_root).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "target path escapes confined root",
        )
    })?;
    let mut components: Vec<&OsStr> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => components.push(name),
            Component::CurDir => {}
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "non-normal path component in confined path",
                ));
            }
        }
    }
    let (mut dir_fd, file_name, parent_dirs): (OwnedFd, &OsStr, &[&OsStr]) =
        if let Some((leaf, parents)) = components.split_last() {
            let root_cstr = to_cstr(canonical_root.as_os_str())?;
            // SAFETY: `root_cstr` is a valid NUL-terminated path string.
            let root_fd = unsafe {
                libc::open(
                    root_cstr.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if root_fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `root_fd` is a valid, newly opened owned file descriptor.
            (unsafe { OwnedFd::from_raw_fd(root_fd) }, *leaf, parents)
        } else {
            // Single-file host path grant (`canonical_target == canonical_root`):
            // reject directories and symlinks, open parent with O_DIRECTORY | O_NOFOLLOW,
            // then open leaf with O_NOFOLLOW below.
            if let Ok(lmeta) = canonical_root.symlink_metadata() {
                if lmeta.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "cannot open confined root directory as a file",
                    ));
                }
                if lmeta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "refusing to follow symlink at confined root",
                    ));
                }
            }
            let parent = canonical_root.parent().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "confined single-file grant has no parent directory",
                )
            })?;
            let leaf = canonical_root.file_name().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "confined single-file grant has no file name",
                )
            })?;
            let parent_cstr = to_cstr(parent.as_os_str())?;
            // SAFETY: `parent_cstr` is a valid NUL-terminated path string.
            let parent_fd = unsafe {
                libc::open(
                    parent_cstr.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if parent_fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `parent_fd` is a valid, newly opened owned file descriptor.
            (unsafe { OwnedFd::from_raw_fd(parent_fd) }, leaf, &[])
        };

    for dir_name in parent_dirs {
        let c_name = to_cstr(dir_name)?;
        if write {
            // SAFETY: `dir_fd` is a valid open directory fd and `c_name` is NUL-terminated.
            let rc = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0o755) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(err);
                }
            }
        }
        // SAFETY: `dir_fd` is a valid open directory fd and `c_name` is NUL-terminated.
        let next_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `next_fd` is a valid, newly opened owned file descriptor.
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    let file_cstr = to_cstr(file_name)?;
    let fd = if write {
        // SAFETY: `dir_fd` is a valid open directory fd and `file_cstr` is NUL-terminated.
        unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                file_cstr.as_ptr(),
                libc::O_WRONLY
                    | libc::O_CREAT
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        }
    } else {
        // SAFETY: `dir_fd` is a valid open directory fd and `file_cstr` is NUL-terminated.
        unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                file_cstr.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        }
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid, newly opened owned file descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn write_confined_file_unix(
    canonical_root: &Path,
    canonical_target: &Path,
    content: &[u8],
) -> std::io::Result<()> {
    use std::ffi::{CString, OsStr};
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Component;

    fn to_cstr(s: &OsStr) -> std::io::Result<CString> {
        CString::new(s.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in path")
        })
    }

    let rel = canonical_target.strip_prefix(canonical_root).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "target path escapes confined root",
        )
    })?;
    let mut components: Vec<&OsStr> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => components.push(name),
            Component::CurDir => {}
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "non-normal path component in confined path",
                ));
            }
        }
    }
    let (mut dir_fd, file_name, parent_dirs): (OwnedFd, &OsStr, &[&OsStr]) =
        if let Some((leaf, parents)) = components.split_last() {
            let root_cstr = to_cstr(canonical_root.as_os_str())?;
            // SAFETY: `root_cstr` is a valid NUL-terminated path string.
            let root_fd = unsafe {
                libc::open(
                    root_cstr.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if root_fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `root_fd` is a valid, newly opened owned file descriptor.
            (unsafe { OwnedFd::from_raw_fd(root_fd) }, *leaf, parents)
        } else {
            // Single-file host path grant (`canonical_target == canonical_root`):
            // reject directories and symlinks, open parent with O_DIRECTORY | O_NOFOLLOW,
            // then open leaf with O_NOFOLLOW below.
            if let Ok(lmeta) = canonical_root.symlink_metadata() {
                if lmeta.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "cannot open confined root directory as a file",
                    ));
                }
                if lmeta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "refusing to follow symlink at confined root",
                    ));
                }
            }
            let parent = canonical_root.parent().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "confined single-file grant has no parent directory",
                )
            })?;
            let leaf = canonical_root.file_name().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "confined single-file grant has no file name",
                )
            })?;
            let parent_cstr = to_cstr(parent.as_os_str())?;
            // SAFETY: `parent_cstr` is a valid NUL-terminated path string.
            let parent_fd = unsafe {
                libc::open(
                    parent_cstr.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if parent_fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `parent_fd` is a valid, newly opened owned file descriptor.
            (unsafe { OwnedFd::from_raw_fd(parent_fd) }, leaf, &[])
        };

    for dir_name in parent_dirs {
        let c_name = to_cstr(dir_name)?;
        // SAFETY: `dir_fd` is a valid open directory fd and `c_name` is NUL-terminated.
        let rc = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0o755) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(err);
            }
        }
        // SAFETY: `dir_fd` is a valid open directory fd and `c_name` is NUL-terminated.
        let next_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `next_fd` is a valid, newly opened owned file descriptor.
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    let file_cstr = to_cstr(file_name)?;
    // Try O_CREAT | O_EXCL first so we know whether we created a brand-new file
    // that should be unlinked if a subsequent write fails.
    // SAFETY: `dir_fd` is a valid open directory fd and `file_cstr` is NUL-terminated.
    let excl_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            file_cstr.as_ptr(),
            libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_EXCL
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    let (fd, created_new) = if excl_fd >= 0 {
        (excl_fd, true)
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(err);
        }
        // SAFETY: `dir_fd` is a valid open directory fd and `file_cstr` is NUL-terminated.
        let existing_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                file_cstr.as_ptr(),
                libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if existing_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        (existing_fd, false)
    };

    // SAFETY: `fd` is a valid, newly opened owned file descriptor.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let write_res = (|| -> std::io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target is not a regular file",
            ));
        }
        file.set_len(0)?;
        file.write_all(content)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        drop(file);
        if created_new {
            // SAFETY: `dir_fd` is the parent directory fd and `file_cstr` is NUL-terminated.
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), file_cstr.as_ptr(), 0);
            }
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(windows)]
fn windows_final_path_for_file(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::io::AsRawHandle as _;

    const FILE_NAME_NORMALIZED: u32 = 0x0;
    const VOLUME_NAME_DOS: u32 = 0x0;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            h_file: *mut std::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
    }

    let handle = file.as_raw_handle();
    let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_DOS;
    // SAFETY: Calling Win32 GetFinalPathNameByHandleW with an open file handle and null/0 buffer
    // queries the required UTF-16 buffer length including the trailing NUL.
    let mut required =
        unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, flags) };
    if required == 0 {
        return Err(std::io::Error::last_os_error());
    }
    for _ in 0..4 {
        let mut buf = vec![0u16; required as usize];
        // SAFETY: `buf` holds `required` UTF-16 code units and `handle` stays open for the call.
        let written =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), required, flags) };
        if written == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if written < required {
            buf.truncate(written as usize);
            return Ok(cordis_permissions::normalize_confined_path(&PathBuf::from(
                OsString::from_wide(&buf),
            )));
        }
        required = if written == required {
            required.checked_add(1).ok_or_else(|| {
                std::io::Error::other(
                    "final path length overflow during GetFinalPathNameByHandleW query",
                )
            })?
        } else {
            written
        };
    }
    Err(std::io::Error::other(
        "final path kept growing during GetFinalPathNameByHandleW query",
    ))
}

#[cfg(windows)]
fn windows_mark_file_for_deletion(file: &std::fs::File) {
    use std::os::windows::io::AsRawHandle as _;

    const FILE_DISPOSITION_INFO: i32 = 4;
    #[repr(C)]
    struct FileDispositionInfo {
        delete_file: u8,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            file_information_class: i32,
            lp_file_information: *const std::ffi::c_void,
            dw_buffer_size: u32,
        ) -> i32;
    }

    let info = FileDispositionInfo { delete_file: 1 };
    // SAFETY: `file` is an open handle opened with DELETE access; `info` is a
    // valid `FILE_DISPOSITION_INFO` payload for the duration of the call.
    let _ = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO,
            (&raw const info).cast::<std::ffi::c_void>(),
            std::mem::size_of::<FileDispositionInfo>() as u32,
        )
    };
}

#[cfg(not(unix))]
fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

#[cfg(not(unix))]
fn ensure_confined_parents_non_unix(
    canonical_root: &Path,
    canonical_target: &Path,
) -> std::io::Result<()> {
    if !cordis_permissions::confined_path_starts_with(canonical_target, canonical_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "target path escapes confined root",
        ));
    }
    let norm_root = cordis_permissions::normalize_confined_path(canonical_root);
    let norm_target = cordis_permissions::normalize_confined_path(canonical_target);
    let root_comp_count = norm_root.components().count();
    let rel_comps: Vec<_> = norm_target.components().skip(root_comp_count).collect();
    if rel_comps.len() <= 1 {
        return Ok(());
    }
    let mut current = norm_root;
    for comp in &rel_comps[..rel_comps.len() - 1] {
        match comp {
            std::path::Component::Normal(seg) => {
                current.push(seg);
                match std::fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
                let meta = std::fs::symlink_metadata(&current)?;
                if is_reparse_or_symlink(&meta) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "refusing to traverse symlink or reparse-point parent directory",
                    ));
                }
                if !meta.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "parent path component is not a directory",
                    ));
                }
            }
            std::path::Component::CurDir => {}
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing non-normal parent path component",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn open_confined_file_non_unix_inner(
    canonical_root: &Path,
    canonical_target: &Path,
    write: bool,
) -> std::io::Result<(std::fs::File, bool)> {
    if !cordis_permissions::confined_path_starts_with(canonical_target, canonical_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "target path escapes confined root",
        ));
    }
    if write {
        ensure_confined_parents_non_unix(canonical_root, canonical_target)?;
    }

    #[cfg(not(windows))]
    {
        if let Ok(lmeta) = std::fs::symlink_metadata(canonical_target) {
            if is_reparse_or_symlink(&lmeta) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing to follow symlink",
                ));
            }
            if !lmeta.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "target is not a regular file",
                ));
            }
        }
    }

    let (file, created_new) = if write {
        let mut create_opts = std::fs::OpenOptions::new();
        create_opts.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const GENERIC_WRITE: u32 = 0x4000_0000;
            const DELETE: u32 = 0x0001_0000;
            create_opts
                .access_mode(GENERIC_WRITE | DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        match create_opts.open(canonical_target) {
            Ok(f) => (f, true),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let mut open_opts = std::fs::OpenOptions::new();
                open_opts.write(true);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt as _;
                    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
                    open_opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
                }
                (open_opts.open(canonical_target)?, false)
            }
            Err(err) => return Err(err),
        }
    } else {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        (opts.open(canonical_target)?, false)
    };

    let cleanup_created = |f: &std::fs::File| {
        if created_new {
            #[cfg(windows)]
            windows_mark_file_for_deletion(f);
            #[cfg(not(windows))]
            {
                let _ = f;
                let _ = std::fs::remove_file(canonical_target);
            }
        }
    };

    let meta = match file.metadata() {
        Ok(m) => m,
        Err(err) => {
            cleanup_created(&file);
            return Err(err);
        }
    };
    if is_reparse_or_symlink(&meta) {
        cleanup_created(&file);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to open symlink or reparse point",
        ));
    }
    if !meta.is_file() {
        cleanup_created(&file);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target is not a regular file",
        ));
    }
    #[cfg(windows)]
    {
        let final_path = match windows_final_path_for_file(&file) {
            Ok(p) => p,
            Err(err) => {
                cleanup_created(&file);
                return Err(err);
            }
        };
        if !cordis_permissions::confined_path_starts_with(&final_path, canonical_root) {
            cleanup_created(&file);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "target escaped confined root during open",
            ));
        }
    }
    #[cfg(not(windows))]
    {
        let post_canon = match std::fs::canonicalize(canonical_target) {
            Ok(p) => p,
            Err(err) => {
                cleanup_created(&file);
                return Err(err);
            }
        };
        if !cordis_permissions::confined_path_starts_with(&post_canon, canonical_root) {
            cleanup_created(&file);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "target escaped confined root during open",
            ));
        }
    }
    Ok((file, created_new))
}

#[cfg(not(unix))]
pub(crate) fn open_confined_file_non_unix(
    canonical_root: &Path,
    canonical_target: &Path,
    write: bool,
) -> std::io::Result<std::fs::File> {
    open_confined_file_non_unix_inner(canonical_root, canonical_target, write).map(|(f, _)| f)
}

#[cfg(not(unix))]
fn write_confined_file_non_unix(
    canonical_root: &Path,
    canonical_target: &Path,
    content: &[u8],
) -> std::io::Result<()> {
    use std::io::Write as _;

    let (mut file, created_new) =
        open_confined_file_non_unix_inner(canonical_root, canonical_target, true)?;
    let write_res = file.set_len(0).and_then(|()| file.write_all(content));
    if let Err(err) = write_res {
        if created_new {
            #[cfg(windows)]
            windows_mark_file_for_deletion(&file);
            #[cfg(not(windows))]
            let _ = std::fs::remove_file(canonical_target);
        }
        return Err(err);
    }
    Ok(())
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
    let canonical = sandbox
        .checker
        .check_fs_path(req_path, false)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
    let matched_root =
        find_matched_fs_root(&sandbox.checker, &canonical, false).ok_or_else(|| {
            deno_error::JsErrorBox::generic(
                "permission denied: target does not match any allowed filesystem root",
            )
        })?;
    #[cfg(unix)]
    let file = open_confined_file_unix(&matched_root, &canonical, false)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("fs read failed: {e}")))?;
    #[cfg(not(unix))]
    let file = open_confined_file_non_unix(&matched_root, &canonical, false)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("fs read failed: {e}")))?;
    let meta = file
        .metadata()
        .map_err(|e| deno_error::JsErrorBox::generic(format!("fs read failed: {e}")))?;
    if !meta.is_file() {
        return Err(deno_error::JsErrorBox::generic(
            "fs read failed: target is not a regular file",
        ));
    }
    if meta.len() > MAX_JS_FS_BYTES as u64 {
        return Err(deno_error::JsErrorBox::generic(format!(
            "fs read failed: file size {} exceeds limit of {MAX_JS_FS_BYTES} bytes",
            meta.len()
        )));
    }
    let mut buf = Vec::new();
    use std::io::Read;
    file.take((MAX_JS_FS_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("fs read failed: {e}")))?;
    if buf.len() > MAX_JS_FS_BYTES {
        return Err(deno_error::JsErrorBox::generic(format!(
            "fs read failed: file content exceeds limit of {MAX_JS_FS_BYTES} bytes"
        )));
    }
    String::from_utf8(buf)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("fs read failed: invalid UTF-8: {e}")))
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
    let canonical = sandbox
        .checker
        .check_fs_path(req_path, true)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))?;
    let dirs = &sandbox.checker.grant().container_dirs;
    for dir in [&dirs.data_dir, &dirs.cache_dir, &dirs.tmp_dir] {
        if let Ok(canon_dir) = std::fs::canonicalize(dir)
            && cordis_permissions::confined_paths_equal(
                &canonical,
                &cordis_permissions::normalize_confined_path(&canon_dir),
            )
        {
            return Err(deno_error::JsErrorBox::generic(
                "fs write failed: cannot overwrite container root directory",
            ));
        }
    }
    let matched_root =
        find_matched_fs_root(&sandbox.checker, &canonical, true).ok_or_else(|| {
            deno_error::JsErrorBox::generic(
                "permission denied: target does not match any allowed filesystem root",
            )
        })?;
    if cordis_permissions::confined_paths_equal(&canonical, &matched_root)
        && matched_root.symlink_metadata().is_ok_and(|m| m.is_dir())
    {
        return Err(deno_error::JsErrorBox::generic(
            "fs write failed: cannot overwrite allowed root directory",
        ));
    }
    #[cfg(unix)]
    {
        write_confined_file_unix(&matched_root, &canonical, content.as_bytes())
            .map_err(|e| deno_error::JsErrorBox::generic(format!("fs write failed: {e}")))
    }
    #[cfg(not(unix))]
    {
        write_confined_file_non_unix(&matched_root, &canonical, content.as_bytes())
            .map_err(|e| deno_error::JsErrorBox::generic(format!("fs write failed: {e}")))
    }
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
    if scheme_lower == "http" && checker.grant().denied_permissions.contains("net:http") {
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
    if !checker.grant().allow_private_net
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
                    .is_some_and(|hex| !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())))
    });
    if is_all_numeric_labels && literal_candidate.parse::<std::net::Ipv4Addr>().is_err() {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: non-standard numeric host '{bare_host}' is blocked"
        )));
    }
    let is_https = scheme_lower == "https";
    let host_ip = literal_candidate.parse::<IpAddr>().ok();
    checker
        .check_net_host_with_scheme(trimmed, host_ip, is_https)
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
