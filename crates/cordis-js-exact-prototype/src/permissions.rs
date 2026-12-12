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
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(&canonical)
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
    /// Scoped host environment variables visible to `op_cordis_env_get`.
    pub host_env: BTreeMap<String, String>,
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

  const ObjectFreeze = Object.freeze;
  const ObjectCreate = Object.create;
  const ObjectDefineProperty = Object.defineProperty;
  const StringCtor = String;
  const ErrorCtor = Error;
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
  const reTest = uncurry(RegExp.prototype.test);

  const urlRe = /^(https?):\/\/([^\/?#]+)(?:[\/?#]|$)/i;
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
  const cordisGuardedFetch = async function cordisGuardedFetch(input, _init) {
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
    if (!reTest(portRe, port)) {
      throw new ErrorCtor(`permission denied: invalid port '${port}' in fetch('${rawUrl}')`);
    }
    const portNum = NumberCtor(port);
    if (!NumberIsInteger(portNum) || portNum < 1 || portNum > 65535) {
      throw new ErrorCtor(`permission denied: invalid port '${port}' in fetch('${rawUrl}')`);
    }
    if (reTest(allNumericHostRe, host) && !reTest(canonicalIpv4Re, host)) {
      throw new ErrorCtor(`permission denied: non-standard numeric host '${host}' in fetch`);
    }
    const isIpv6 = strIncludes(host, ":");
    const hostPort = isIpv6 ? `[${host}]:${port}` : `${host}:${port}`;
    opNetCheckConnect(scheme, hostPort);
    const res = ObjectCreate(null);
    res.ok = true;
    res.status = 200;
    res.url = rawUrl;
    res.guardedHost = hostPort;
    return ObjectFreeze(res);
  };
  ObjectDefineProperty(globalThis, "fetch", {
    value: ObjectFreeze(cordisGuardedFetch),
    writable: false,
    configurable: false,
    enumerable: true,
  });

  // Hide raw Deno.core.ops and internal Cordis host bridges from untrusted guest code.
  for (const internalGlobal of ["Deno", "__cordisCore", "__cordisOps"]) {
    try {
      delete globalThis[internalGlobal];
    } catch {
      // Verified below.
    }
    if (internalGlobal in globalThis) {
      try {
        ObjectDefineProperty(globalThis, internalGlobal, {
          value: undefined,
          writable: false,
          configurable: false,
          enumerable: false,
        });
      } catch {
        // Verified below.
      }
    }
  }
  if ("Deno" in globalThis || "__cordisCore" in globalThis || "__cordisOps" in globalThis) {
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
    let package_root = std::fs::canonicalize(&package_root)
        .with_context(|| format!("canonicalize package root {}", package_root.display()))?;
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

    let mut runtime = crate::compatibility_runtime_confined(Arc::clone(&checker), package_root);
    runtime.op_state().borrow_mut().put(JsSandboxState {
        checker: Arc::clone(&checker),
        host_env,
    });
    runtime
        .execute_script("<cordis:sandbox-shim>", SANDBOX_SHIM_JS)
        .map_err(|e| anyhow!("failed to install JS sandbox shim: {e}"))?;
    Ok((runtime, checker))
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
        let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if canonical_target.starts_with(&canon_root) {
            return Some(canon_root);
        }
    }
    let extra_roots = if write {
        &grant.granted_write_paths
    } else {
        &grant.granted_paths
    };
    for root in extra_roots {
        let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if canonical_target.starts_with(&canon_root) {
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
    let (file_name, parent_dirs) = components.split_last().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot open confined root directory as a file",
        )
    })?;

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
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };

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
    let file = {
        let _ = &matched_root;
        let mut open_opts = std::fs::OpenOptions::new();
        open_opts.read(true);
        open_opts
            .open(&canonical)
            .map_err(|e| deno_error::JsErrorBox::generic(format!("fs read failed: {e}")))?
    };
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
    let canon_data = std::fs::canonicalize(&dirs.data_dir).unwrap_or_else(|_| dirs.data_dir.clone());
    let canon_cache =
        std::fs::canonicalize(&dirs.cache_dir).unwrap_or_else(|_| dirs.cache_dir.clone());
    let canon_tmp = std::fs::canonicalize(&dirs.tmp_dir).unwrap_or_else(|_| dirs.tmp_dir.clone());
    if canonical == canon_data || canonical == canon_cache || canonical == canon_tmp {
        return Err(deno_error::JsErrorBox::generic(
            "fs write failed: cannot overwrite container root directory",
        ));
    }
    let matched_root =
        find_matched_fs_root(&sandbox.checker, &canonical, true).ok_or_else(|| {
            deno_error::JsErrorBox::generic(
                "permission denied: target does not match any allowed filesystem root",
            )
        })?;
    if canonical == matched_root {
        return Err(deno_error::JsErrorBox::generic(
            "fs write failed: cannot overwrite allowed root directory",
        ));
    }
    #[cfg(unix)]
    let mut file = open_confined_file_unix(&matched_root, &canonical, true)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("fs write failed: {e}")))?;
    #[cfg(not(unix))]
    let mut file = {
        if let Some(parent) = canonical.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| deno_error::JsErrorBox::generic(format!("fs write failed: {e}")))?;
        }
        let mut open_opts = std::fs::OpenOptions::new();
        open_opts.write(true).create(true);
        open_opts
            .open(&canonical)
            .map_err(|e| deno_error::JsErrorBox::generic(format!("fs write failed: {e}")))?
    };
    let meta = file
        .metadata()
        .map_err(|e| deno_error::JsErrorBox::generic(format!("fs write failed: {e}")))?;
    if !meta.is_file() {
        return Err(deno_error::JsErrorBox::generic(
            "fs write failed: target is not a regular file",
        ));
    }
    file.set_len(0)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("fs write failed: {e}")))?;
    use std::io::Write;
    file.write_all(content.as_bytes())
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
    let scheme_lower = scheme.trim().to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return Err(deno_error::JsErrorBox::generic(format!(
            "permission denied: unsupported URL scheme '{scheme}'"
        )));
    }
    if scheme_lower == "http" && sandbox.checker.grant().denied_permissions.contains("net:http") {
        return Err(deno_error::JsErrorBox::generic(
            "permission denied: plaintext net:http is explicitly denied",
        ));
    }
    // Validate authority, port, and host strictly on the Rust side (never trust JS shim alone).
    let trimmed = host_port.trim();
    if trimmed.is_empty() || trimmed.contains('@') || trimmed.chars().any(char::is_whitespace) {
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
    let literal_candidate = if let Some((base, _zone)) = normalized_host.split_once('%') {
        if base.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(deno_error::JsErrorBox::generic(format!(
                "permission denied: percent encoding not allowed in host '{bare_host}'"
            )));
        }
        base
    } else {
        normalized_host
    };
    let host_lower = normalized_host.to_ascii_lowercase();
    if !sandbox.checker.grant().allow_private_net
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
    let host_ip = literal_candidate.parse::<IpAddr>().ok();
    sandbox
        .checker
        .check_net_host_with_scheme(trimmed, host_ip, scheme_lower == "https")
        .map_err(|e| deno_error::JsErrorBox::generic(format!("permission denied: {e}")))
}
