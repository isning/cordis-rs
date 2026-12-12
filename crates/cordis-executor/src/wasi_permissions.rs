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

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use cordis_permissions::{PermissionChecker, PermissionError, is_private_or_metadata_ip};
use wasmtime::{Caller, Engine, Linker, Module, Store};
use wasmtime_wasi::sockets::SocketAddrUse;
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder};

/// Builds a fail-closed [`WasiCtx`] governed by `checker`.
///
/// - Mounts `/data` (read-only unless `fs.write` is granted), `/cache` (read-write), and
///   `/tmp` (read-write) from the plugin's isolated container directories.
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
    std::fs::create_dir_all(&grant.container_dirs.data_dir)
        .map_err(|e| format!("failed to create data_dir: {e}"))?;
    std::fs::create_dir_all(&grant.container_dirs.cache_dir)
        .map_err(|e| format!("failed to create cache_dir: {e}"))?;
    std::fs::create_dir_all(&grant.container_dirs.tmp_dir)
        .map_err(|e| format!("failed to create tmp_dir: {e}"))?;

    let read_explicitly_denied = grant.denied_permissions.contains("fs:read");
    if !read_explicitly_denied {
        let can_write = checker.check_permission("fs.write").is_ok();
        let write_explicitly_denied = grant.denied_permissions.contains("fs:write");
        let data_perms = if can_write {
            FsPerms::ReadWrite
        } else {
            FsPerms::ReadOnly
        };
        let scratch_perms = if write_explicitly_denied {
            FsPerms::ReadOnly
        } else {
            FsPerms::ReadWrite
        };

        builder
            .preopened_dir(&grant.container_dirs.data_dir, "/data", data_perms)
            .map_err(|e| format!("failed to preopen /data: {e}"))?;
        builder
            .preopened_dir(&grant.container_dirs.cache_dir, "/cache", scratch_perms)
            .map_err(|e| format!("failed to preopen /cache: {e}"))?;
        builder
            .preopened_dir(&grant.container_dirs.tmp_dir, "/tmp", scratch_perms)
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
    let domain = match addr_use {
        SocketAddrUse::TcpBind
        | SocketAddrUse::TcpListen
        | SocketAddrUse::TcpAccept
        | SocketAddrUse::UdpBind => "net.listen",
        _ => "net.connect",
    };
    if checker.check_permission(domain).is_err() {
        return false;
    }
    let grant = checker.grant();
    if domain == "net.connect" && grant.denied_permissions.contains("net:https") {
        return false;
    }
    if is_private_or_metadata_ip(addr.ip()) && !grant.allow_private_net {
        return false;
    }
    let canonical_addr_ip = match addr.ip() {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    let is_denied = grant.denied_hosts.iter().any(|denied| {
        let Some((rule_host, rule_port)) = cordis_permissions::parse_host_rule(denied) else {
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
    });
    if is_denied {
        return false;
    }
    if domain == "net.connect" || domain == "net.listen" {
        if grant.granted_hosts.is_empty() {
            return grant.preset == cordis_permissions::PermissionPreset::Trusted;
        }
        // Fail-closed at the raw socket layer: only permit connections/binds to IPs
        // explicitly matched by an IP rule in `granted_hosts` (with matching
        // port when specified). Hostname rules must be validated via
        // `check_wasm_outbound_connect` with verified DNS resolution rather than
        // allowing arbitrary public IPs that happen to share a port.
        let ip_matched = grant.granted_hosts.iter().any(|rule| {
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
        });
        if !ip_matched {
            return false;
        }
    }
    true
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
            plugin_id: checker.grant().plugin_id.clone(),
            permission: "net:connect".to_owned(),
            resource: host_port.to_owned(),
            reason: "outbound connect requires at least one DNS-resolved IP for SSRF validation"
                .to_owned(),
        });
    }
    for &ip in resolved_ips {
        checker.check_net_host(host_port, Some(ip))?;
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
    /// Bounded Wasmtime linear memory/table limits enforced on the probe store.
    store_limits: wasmtime::StoreLimits,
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
            match state.checker.check_fs_path(std::path::Path::new(&path_str), false) {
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

/// Convenience helper to instantiate a Core Wasm module with `cordis_host` permission imports
/// and invoke an exported `() -> i32` probe function.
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
