//! Wasmtime WASI host-side permission enforcement backed by `cordis-permissions`.
//!
//! Enforces three boundaries for Wasm plugins:
//! 1. **Filesystem preopen**: mounts only the plugin's isolated `data_dir` (`/data`),
//!    `cache_dir` (`/cache`), and `tmp_dir` (`/tmp`) container directories with strict
//!    `FsPerms` (`ReadOnly` vs `ReadWrite`), omitting preopens when `fs:read` is denied.
//! 2. **Environment allowlist**: injects only variables explicitly approved by `env.read`.
//! 3. **Outbound network & SSRF guard**: wires `socket_addr_check` + host allowlist checks so
//!    unlisted hosts and private/loopback/cloud-metadata IPs are blocked fail-closed unless
//!    explicitly permitted.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use cordis_permissions::{
    ContainerDirs, FsAccessMode, NetConnectTarget, NetListenTarget, PermissionChecker,
    PermissionError, PluginAuthority, is_private_or_metadata_ip, normalize_permission_id_cow,
};

/// Constructs a fail-closed, deny-all [`PluginAuthority`] with empty container
/// directory paths for executor definitions that have not been given an explicit
/// authority.
pub(crate) fn default_restricted_authority(plugin_id: &str) -> Arc<PluginAuthority> {
    Arc::new(PluginAuthority::restricted_deny_all(
        plugin_id,
        ContainerDirs {
            data_dir: PathBuf::new(),
            cache_dir: PathBuf::new(),
            tmp_dir: PathBuf::new(),
        },
    ))
}

/// Evaluates whether `authority` permits capability `name` for `scope` (fail-closed).
///
/// Explicit denies on either the unscoped capability or `<name>:<scope>` always
/// win. Otherwise, either a scoped grant (`<name>:<scope>`) or an unscoped grant
/// (`<name>`) satisfies the check.
pub(crate) fn check_authority_capability(
    authority: &PluginAuthority,
    name: &str,
    scope: &str,
) -> bool {
    let name_trimmed = name.trim();
    if name_trimmed.is_empty() {
        return false;
    }
    let checker = authority.checker();
    let canonical = normalize_permission_id_cow(name_trimmed);
    let canon = canonical.as_ref();
    let rules = checker.rules();
    if rules.denied_permissions().contains(canon) {
        return false;
    }
    let scope_trimmed = scope.trim();
    if !scope_trimmed.is_empty() && scope_trimmed != "*" {
        let scoped_raw = format!("{canon}:{scope_trimmed}");
        let scoped_canon = normalize_permission_id_cow(&scoped_raw);
        if rules.denied_permissions().contains(scoped_canon.as_ref()) {
            return false;
        }
        if checker.check_permission(scoped_canon.as_ref()).is_ok() {
            return true;
        }
        // Target-scoped built-in domains must enforce their concrete target
        // allowlists, SSRF guards, and portless/path denies directly without
        // falling back to the unscoped domain permission.
        match canon {
            "net:listen" => return false,
            "net:connect" => {
                return checker
                    .check_net_connect(NetConnectTarget::new(scope_trimmed))
                    .is_ok();
            }
            "net:https" => {
                return checker
                    .check_net_connect(NetConnectTarget::new(scope_trimmed).with_https(true))
                    .is_ok();
            }
            "net:http" => {
                return checker
                    .check_net_connect(NetConnectTarget::new(scope_trimmed).with_https(false))
                    .is_ok();
            }
            "fs:read" => {
                return checker
                    .check_fs_path(std::path::Path::new(scope_trimmed), FsAccessMode::Read)
                    .is_ok();
            }
            "fs:write" => {
                return checker
                    .check_fs_path(std::path::Path::new(scope_trimmed), FsAccessMode::Write)
                    .is_ok();
            }
            "env:read" => return checker.check_env_var(scope_trimmed).is_ok(),
            _ => {}
        }
    }
    checker.check_permission(canon).is_ok()
}

thread_local! {
    static ACTIVE_HOST_CALLER: Cell<Option<NonNull<Arc<PluginAuthority>>>> = const { Cell::new(None) };
}

pub(crate) struct HostCallerGuard {
    prev: Option<NonNull<Arc<PluginAuthority>>>,
}

impl Drop for HostCallerGuard {
    #[inline]
    fn drop(&mut self) {
        ACTIVE_HOST_CALLER.with(|cell| cell.set(self.prev));
    }
}

#[inline]
pub(crate) fn enter_host_caller_authority(
    authority: Option<&Arc<PluginAuthority>>,
) -> HostCallerGuard {
    let prev = ACTIVE_HOST_CALLER.with(|cell| cell.replace(authority.map(NonNull::from)));
    HostCallerGuard { prev }
}

#[inline]
pub(crate) fn current_host_caller_authority() -> Option<Arc<PluginAuthority>> {
    ACTIVE_HOST_CALLER.with(|cell| {
        cell.get()
            // SAFETY: pointer is valid for the duration of the active HostCallerGuard/poll.
            .map(|ptr| Arc::clone(unsafe { ptr.as_ref() }))
    })
}

pub(crate) struct ScopedHostCallerFuture<F> {
    authority: Option<Arc<PluginAuthority>>,
    inner: F,
}

impl<F: Future> Future for ScopedHostCallerFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // SAFETY: `self` is pinned for the duration of `poll`, so `&this.authority`
        // remains valid for the entire `_guard` lifetime, and `inner` is structurally pinned.
        let this = unsafe { self.get_unchecked_mut() };
        let _guard = enter_host_caller_authority(this.authority.as_ref());
        let inner = unsafe { Pin::new_unchecked(&mut this.inner) };
        inner.poll(cx)
    }
}

pub(crate) fn with_host_caller_authority<F: Future>(
    authority: Option<Arc<PluginAuthority>>,
    inner: F,
) -> ScopedHostCallerFuture<F> {
    ScopedHostCallerFuture { authority, inner }
}
use wasmtime::{Caller, Linker};
#[cfg(test)]
use wasmtime::{Engine, Module, Store};
use wasmtime_wasi::sockets::SocketAddrUse;
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder};

/// Builds a fail-closed [`WasiCtx`] governed by `checker`.
///
/// - Mounts `/data`, `/cache`, and `/tmp` from the plugin's isolated container directories
///   only when `fs.read` is permitted, as read-only unless `fs.write` is granted and not denied.
/// - Injects only environment variables from `host_env` that pass [`PermissionChecker::check_env_var`].
/// - Installs a `socket_addr_check` callback that rejects outbound connections when `net.connect`
///   is not granted or when the resolved IP is private/loopback/metadata without `allow_private_ips`.
pub fn build_confined_wasi_ctx(
    checker: Arc<PermissionChecker>,
    host_env: &BTreeMap<String, String>,
) -> Result<WasiCtx, String> {
    let mut builder = WasiCtxBuilder::new();
    let grant = checker.grant();

    // 1. Preopen only the plugin's isolated container directories.
    let read_explicitly_denied = grant.denied_permissions().contains("fs:read");
    let can_read = checker.check_permission("fs.read").is_ok() && !read_explicitly_denied;
    if can_read {
        std::fs::create_dir_all(&grant.container_dirs().data_dir)
            .map_err(|e| format!("failed to create data_dir: {e}"))?;
        std::fs::create_dir_all(&grant.container_dirs().cache_dir)
            .map_err(|e| format!("failed to create cache_dir: {e}"))?;
        std::fs::create_dir_all(&grant.container_dirs().tmp_dir)
            .map_err(|e| format!("failed to create tmp_dir: {e}"))?;

        let write_explicitly_denied = grant.denied_permissions().contains("fs:write");
        let can_write = checker.check_permission("fs.write").is_ok() && !write_explicitly_denied;
        let dir_perms = if can_write {
            FsPerms::ReadWrite
        } else {
            FsPerms::ReadOnly
        };

        builder
            .preopened_dir(&grant.container_dirs().data_dir, "/data", dir_perms)
            .map_err(|e| format!("failed to preopen /data: {e}"))?;
        builder
            .preopened_dir(&grant.container_dirs().cache_dir, "/cache", dir_perms)
            .map_err(|e| format!("failed to preopen /cache: {e}"))?;
        builder
            .preopened_dir(&grant.container_dirs().tmp_dir, "/tmp", dir_perms)
            .map_err(|e| format!("failed to preopen /tmp: {e}"))?;
    }

    // 2. Inject only allowlisted environment variables.
    for (k, v) in host_env {
        if checker.check_env_var(k).is_ok() {
            builder.env(k, v);
        }
    }

    // 3. Enforce outbound network & SSRF guard at the WASI socket layer.
    let net_checker = Arc::clone(&checker);
    builder.socket_addr_check(move |addr: SocketAddr, addr_use: SocketAddrUse| {
        let net_checker = Arc::clone(&net_checker);
        Box::pin(async move { check_wasi_socket_addr(&net_checker, addr, addr_use) })
    });

    Ok(builder.build())
}

/// Evaluates whether a WASI socket operation to `addr` is permitted under `checker`.
pub fn check_wasi_socket_addr(
    checker: &PermissionChecker,
    addr: SocketAddr,
    addr_use: SocketAddrUse,
) -> bool {
    let grant = checker.grant();
    let canonical_addr_ip = match addr.ip() {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    let ip_rule_matches = |rule: &str| -> bool {
        let Some((rule_host, rule_port)) = cordis_permissions::parse_host_rule(rule) else {
            return false;
        };
        let Ok(rule_ip) = rule_host.parse::<IpAddr>() else {
            return false;
        };
        let canonical_rule_ip = match rule_ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 => v4,
        };
        canonical_rule_ip == canonical_addr_ip && rule_port.is_none_or(|p| p == addr.port())
    };
    let ip_rule_matches_host = |rule: &str| -> bool {
        let Some((rule_host, _)) = cordis_permissions::parse_host_rule(rule) else {
            return false;
        };
        let Ok(rule_ip) = rule_host.parse::<IpAddr>() else {
            return false;
        };
        let canonical_rule_ip = match rule_ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 => v4,
        };
        canonical_rule_ip == canonical_addr_ip
    };

    let inbound_peer_allowed = || -> bool {
        if grant.denied_permissions().contains("net:listen") {
            return false;
        }
        let has_listen_grant = grant
            .granted_permissions()
            .iter()
            .filter_map(|p| p.strip_prefix("net:listen:"))
            .any(|target| {
                let Some((rule_host, _)) = cordis_permissions::parse_host_rule(target) else {
                    return false;
                };
                let Ok(rule_ip) = rule_host.parse::<IpAddr>() else {
                    return false;
                };
                (!is_private_or_metadata_ip(rule_ip) || grant.allow_private_listen())
                    && !grant
                        .denied_permissions()
                        .iter()
                        .filter_map(|p| p.strip_prefix("net:listen:"))
                        .any(|denied| cordis_permissions::host_rule_matches(denied, target))
                    && !grant
                        .denied_hosts()
                        .iter()
                        .any(|denied| cordis_permissions::host_rule_matches(denied, target))
            });
        if !has_listen_grant {
            return false;
        }
        if is_private_or_metadata_ip(addr.ip()) && !grant.allow_private_listen() {
            return false;
        }
        !grant.denied_hosts().iter().any(|denied| ip_rule_matches(denied))
    };

    match addr_use {
        SocketAddrUse::TcpAccept => {
            return inbound_peer_allowed();
        }
        SocketAddrUse::UdpReceive => {
            if inbound_peer_allowed() {
                return true;
            }
            // Fall through to outbound `net.connect` / `granted_hosts` checks so
            // outbound-only UDP clients can still receive replies from allowed peers.
        }
        SocketAddrUse::TcpBind | SocketAddrUse::UdpBind
            if canonical_addr_ip.is_unspecified() && addr.port() == 0 =>
        {
            // Wasmtime performs an implicit ephemeral bind (`0.0.0.0:0` or `[::]:0`)
            // before outbound `TcpConnect` / `UdpSend` on unbound sockets. Permit
            // this only when outbound networking is granted; actual listening is
            // still gated by `SocketAddrUse::TcpListen`.
            let has_usable_ip_target = grant.granted_hosts().iter().any(|rule| {
                let Some((rule_host, _)) = cordis_permissions::parse_host_rule(rule) else {
                    return false;
                };
                let Ok(rule_ip) = rule_host.parse::<IpAddr>() else {
                    return false;
                };
                (!is_private_or_metadata_ip(rule_ip) || grant.allow_private_net())
                    && !grant
                        .denied_hosts()
                        .iter()
                        .any(|denied| cordis_permissions::host_rule_matches(denied, rule))
            });
            if checker.check_permission("net.connect").is_ok()
                && !grant.denied_permissions().contains("net:https")
                && has_usable_ip_target
            {
                return true;
            }
            // Fall through to explicit `net.listen` check so listen-only plugins
            // can bind an ephemeral port on `0.0.0.0:0` / `[::]:0` when permitted.
            if grant
                .denied_hosts()
                .iter()
                .any(|denied| ip_rule_matches_host(denied))
            {
                return false;
            }
            let host = canonical_addr_ip.to_string();
            return checker
                .check_net_listen(NetListenTarget {
                    host: &host,
                    port: None,
                    resolved_ip: Some(addr.ip()),
                })
                .is_ok();
        }
        SocketAddrUse::TcpBind | SocketAddrUse::TcpListen | SocketAddrUse::UdpBind => {
            let denied = if addr.port() == 0 {
                grant
                    .denied_hosts()
                    .iter()
                    .any(|denied| ip_rule_matches_host(denied))
            } else {
                grant
                    .denied_hosts()
                    .iter()
                    .any(|denied| ip_rule_matches(denied))
            };
            if denied {
                return false;
            }
            let host = canonical_addr_ip.to_string();
            let port = (addr.port() != 0).then_some(addr.port());
            return checker
                .check_net_listen(NetListenTarget {
                    host: &host,
                    port,
                    resolved_ip: Some(addr.ip()),
                })
                .is_ok();
        }
        _ => {}
    }

    if checker.check_permission("net.connect").is_err() {
        return false;
    }
    if grant.denied_permissions().contains("net:https") {
        return false;
    }
    if is_private_or_metadata_ip(addr.ip()) && !grant.allow_private_net() {
        return false;
    }
    if grant.denied_hosts().iter().any(|denied| ip_rule_matches(denied)) {
        return false;
    }
    if grant.granted_hosts().is_empty() {
        return false;
    }
    // Fail-closed at the raw socket layer: only permit outbound connections to IPs
    // explicitly matched by an IP rule in `granted_hosts` (with matching
    // port when specified). Hostname rules must be validated via
    // `check_wasm_outbound_connect` with verified DNS resolution rather than
    // allowing arbitrary public IPs that happen to share a port.
    grant.granted_hosts().iter().any(|rule| ip_rule_matches(rule))
}

/// Host-side check for Wasm outbound network connect (host allowlist + DNS-resolved IP SSRF guard).
/// Fails closed if `resolved_ips` is empty so DNS resolution cannot be skipped.
pub fn check_wasm_outbound_connect(
    checker: &PermissionChecker,
    host_port: &str,
    resolved_ips: &[IpAddr],
) -> Result<(), PermissionError> {
    if resolved_ips.is_empty() {
        return Err(PermissionError::Denied {
            plugin_id: checker.grant().plugin_id().to_string(),
            permission: "net:connect".to_owned(),
            resource: host_port.to_owned(),
            reason: "outbound connect requires at least one DNS-resolved IP for SSRF validation"
                .to_owned(),
        });
    }
    for &ip in resolved_ips {
        checker.check_net_connect(NetConnectTarget { host: host_port, port: None, resolved_ip: Some(ip), is_https: None })?;
    }
    Ok(())
}

/// Store state for executing sandboxed Core Wasm modules against `PermissionChecker` host imports.
pub struct PermissionedWasmStoreState {
    /// Active permission checker for this plugin instance.
    pub checker: Arc<PermissionChecker>,
    /// Simulated or real host environment map visible to the host import.
    pub host_env: BTreeMap<String, String>,
    /// Last denial reason recorded by host imports for diagnostics.
    pub last_denial: Option<String>,
    /// Bounded Wasmtime linear memory/table limits enforced on the store.
    store_limits: wasmtime::StoreLimits,
}

impl PermissionedWasmStoreState {
    /// Creates a new store state for executing permissioned Core Wasm modules.
    pub fn new(
        checker: Arc<PermissionChecker>,
        host_env: BTreeMap<String, String>,
        store_limits: wasmtime::StoreLimits,
    ) -> Self {
        Self {
            checker,
            host_env,
            last_denial: None,
            store_limits,
        }
    }

    /// Returns a mutable reference to the Wasmtime store limits for `Store::limiter`.
    pub fn store_limits_mut(&mut self) -> &mut wasmtime::StoreLimits {
        &mut self.store_limits
    }
}

/// Links Cordis host permission imports (`cordis_host::{fs_read, env_has, net_connect}`)
/// onto a Core Wasm [`Linker`] so guests are enforced fail-closed by [`PermissionChecker`].
///
/// Return convention to Wasm guest:
/// - `0`: allowed (for `env_has`: allowed and key is present in `host_env`)
/// - `1`: (for `env_has` only) allowed, but key is absent from `host_env`
/// - `-1`: permission denied (reason stored in `state.last_denial`)
/// - `-2`: invalid UTF-8 / memory read error
pub fn link_permissioned_host_imports(
    linker: &mut Linker<PermissionedWasmStoreState>,
) -> wasmtime::Result<()> {
    linker.func_wrap(
        "cordis_host",
        "fs_read",
        |mut caller: Caller<'_, PermissionedWasmStoreState>, ptr: i32, len: i32| -> i32 {
            let Some(path_str) = read_guest_str(&mut caller, ptr, len) else {
                return -2;
            };
            let state = caller.data_mut();
            match state.checker.check_fs_path(std::path::Path::new(&path_str), FsAccessMode::Read) {
                Ok(_) => 0,
                Err(err) => {
                    state.last_denial = Some(err.to_string());
                    -1
                }
            }
        },
    )?;

    linker.func_wrap(
        "cordis_host",
        "env_has",
        |mut caller: Caller<'_, PermissionedWasmStoreState>, ptr: i32, len: i32| -> i32 {
            let Some(key) = read_guest_str(&mut caller, ptr, len) else {
                return -2;
            };
            let state = caller.data_mut();
            match state.checker.check_env_var(&key) {
                Ok(()) => i32::from(!state.host_env.contains_key(&key)),
                Err(err) => {
                    state.last_denial = Some(err.to_string());
                    -1
                }
            }
        },
    )?;

    linker.func_wrap(
        "cordis_host",
        "net_connect",
        |mut caller: Caller<'_, PermissionedWasmStoreState>,
         host_ptr: i32,
         host_len: i32,
         ip_ptr: i32,
         ip_len: i32|
         -> i32 {
            let Some(host_port) = read_guest_str(&mut caller, host_ptr, host_len) else {
                return -2;
            };
            let Some(ip_str) = read_guest_str(&mut caller, ip_ptr, ip_len) else {
                return -2;
            };
            let Ok(ip) = ip_str.parse::<IpAddr>() else {
                return -2;
            };
            let state = caller.data_mut();
            match check_wasm_outbound_connect(&state.checker, &host_port, &[ip]) {
                Ok(()) => 0,
                Err(err) => {
                    state.last_denial = Some(err.to_string());
                    -1
                }
            }
        },
    )?;

    Ok(())
}

/// Test-only helper to instantiate a Core Wasm module with `cordis_host` permission imports
/// and invoke an exported `() -> i32` probe function (`AP-41`).
#[cfg(test)]
pub fn run_permissioned_wasm_probe(
    wasm_bytes: &[u8],
    export_fn: &str,
    checker: Arc<PermissionChecker>,
    host_env: BTreeMap<String, String>,
) -> Result<(i32, Option<String>), String> {
    let mut config = wasmtime::Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config).map_err(|e| e.to_string())?;
    let module = Module::new(&engine, wasm_bytes).map_err(|e| e.to_string())?;
    let mut linker = Linker::new(&engine);
    link_permissioned_host_imports(&mut linker).map_err(|e| e.to_string())?;

    let store_limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .instances(4)
        .memories(2)
        .tables(4)
        .build();
    let mut store = Store::new(
        &engine,
        PermissionedWasmStoreState {
            checker,
            host_env,
            last_denial: None,
            store_limits,
        },
    );
    store.limiter(|s| &mut s.store_limits);
    store.set_fuel(10_000_000).map_err(|e| e.to_string())?;
    let instance = linker
        .instantiate(&mut store, &module)
        .map_err(|e| e.to_string())?;
    let func = instance
        .get_typed_func::<(), i32>(&mut store, export_fn)
        .map_err(|e| e.to_string())?;
    let rc = func.call(&mut store, ()).map_err(|e| e.to_string())?;
    Ok((rc, store.data().last_denial.clone()))
}

const MAX_GUEST_STR_LEN: usize = 64 * 1024;

fn read_guest_str(
    caller: &mut Caller<'_, PermissionedWasmStoreState>,
    ptr: i32,
    len: i32,
) -> Option<String> {
    if len < 0 {
        return None;
    }
    let len_usize = usize::try_from(len).ok()?;
    if len_usize > MAX_GUEST_STR_LEN {
        return None;
    }
    let mem = caller.get_export("memory")?.into_memory()?;
    let data = mem.data(&caller);
    let start = (ptr as u32) as usize;
    let end = start.checked_add(len_usize)?;
    let slice = data.get(start..end)?;
    std::str::from_utf8(slice).ok().map(str::to_owned)
}
