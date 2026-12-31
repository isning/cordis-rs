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
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use cordis_permissions::{
    FsAccessMode, NetConnectTarget, PermissionChecker, PermissionError, PluginAuthority,
    canonicalize_ip_addr, is_non_public_ip,
};

/// Constructs a fail-closed, deny-all [`PluginAuthority`] without container
/// directories for executor definitions that have not been given an explicit
/// authority.
pub(crate) fn default_restricted_authority(plugin_id: &str) -> Arc<PluginAuthority> {
    Arc::new(PluginAuthority::restricted_deny_all(plugin_id, None))
}

/// Sentinel-free target-scoped capability check for `(domain, scope)`.
///
/// Rejects empty `domain`, empty `scope`, and any `'*'` wildcard character.
#[inline]
pub(crate) fn check_scoped_authority_capability(
    authority: &PluginAuthority,
    domain: &str,
    scope: &str,
) -> bool {
    authority.checker().check_domain_scope(domain, scope)
}

/// Sentinel-free domain-level probe for unscoped capabilities (e.g. `fs:read`
/// before reading `container_dir` or empty-prefix wire subscriptions).
#[inline]
pub(crate) fn check_domain_authority_capability(authority: &PluginAuthority, domain: &str) -> bool {
    authority.checker().is_domain_active(domain)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DescriptorPermissionError {
    Invalid(String),
    Denied { name: String, scope: String },
}

const MAX_DESCRIPTOR_PERMISSIONS_JSON_BYTES: usize = 64 * 1024;

/// Validates a plugin descriptor's `permissions_json` (either a legacy JSON
/// capability array or a structured `PermissionEntitlements` object) against
/// `authority` without `"*"` wildcard sentinels, enforcing a `64 KiB` size cap.
pub(crate) fn validate_descriptor_permissions_json(
    authority: &PluginAuthority,
    metrics: Option<&crate::sandbox::ExecutorMetrics>,
    permissions_json: &str,
) -> Result<(), DescriptorPermissionError> {
    if permissions_json.len() > MAX_DESCRIPTOR_PERMISSIONS_JSON_BYTES {
        return Err(DescriptorPermissionError::Invalid(format!(
            "permissions_json size {} exceeds {MAX_DESCRIPTOR_PERMISSIONS_JSON_BYTES}-byte limit",
            permissions_json.len()
        )));
    }
    let perms_raw = permissions_json.trim();
    if perms_raw.is_empty() {
        return Ok(());
    }
    let parsed: serde_json::Value = serde_json::from_str(perms_raw).map_err(|err| {
        DescriptorPermissionError::Invalid(format!(
            "invalid permissions_json in plugin descriptor: {err}"
        ))
    })?;
    match parsed {
        serde_json::Value::Array(items) => {
            for item in items {
                let (cap_name, cap_scope) = match item {
                    serde_json::Value::String(name) if !name.trim().is_empty() => (name, None),
                    serde_json::Value::Object(map) => {
                        let Some(name) = map
                            .get("name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.trim().is_empty())
                        else {
                            return Err(DescriptorPermissionError::Invalid(
                                "permissions_json object entry missing non-empty `name`".into(),
                            ));
                        };
                        let scope = match map.get("scope") {
                            None | Some(serde_json::Value::Null) => None,
                            Some(serde_json::Value::String(s)) => Some(s.clone()),
                            Some(_) => {
                                return Err(DescriptorPermissionError::Invalid(
                                    "permissions_json `scope` must be a string".into(),
                                ));
                            }
                        };
                        (name.to_owned(), scope)
                    }
                    _ => {
                        return Err(DescriptorPermissionError::Invalid(
                            "permissions_json array contains invalid capability entry".into(),
                        ));
                    }
                };
                let permitted = match cap_scope.as_deref() {
                    Some(scope_str) => {
                        check_scoped_authority_capability(authority, &cap_name, scope_str)
                    }
                    None => authority.checker().check_scoped_permission(&cap_name),
                };
                if !permitted {
                    if let Some(m) = metrics {
                        m.record_permission_denial();
                    }
                    return Err(DescriptorPermissionError::Denied {
                        name: cap_name,
                        scope: cap_scope.unwrap_or_default(),
                    });
                }
            }
            Ok(())
        }
        serde_json::Value::Object(_) => {
            let entitlements: cordis_permissions::PermissionEntitlements =
                serde_json::from_value(parsed).map_err(|err| {
                    DescriptorPermissionError::Invalid(format!(
                        "invalid PermissionEntitlements object in permissions_json: {err}"
                    ))
                })?;
            entitlements
                .validate(authority.plugin_id())
                .map_err(|reason| {
                    DescriptorPermissionError::Invalid(format!(
                        "invalid PermissionEntitlements in permissions_json: {reason}"
                    ))
                })?;
            let required_only = cordis_permissions::PermissionEntitlements {
                optional: Vec::new(),
                ..entitlements
            };
            let items = authority.checker().audit_entitlements(&required_only, "en");
            if let Some(denied) = items.into_iter().find(|item| !item.granted) {
                if let Some(m) = metrics {
                    m.record_permission_denial();
                }
                return Err(DescriptorPermissionError::Denied {
                    name: denied.id,
                    scope: denied.description,
                });
            }
            Ok(())
        }
        _ => Err(DescriptorPermissionError::Invalid(
            "permissions_json must be a JSON array or PermissionEntitlements object".into(),
        )),
    }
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

    // 1. Preopen only the plugin's isolated container directories when configured.
    if checker.is_domain_active("fs:read")
        && let Some(dirs) = grant.container_dirs()
    {
        cordis_bundle::safe_fs::ensure_private_dir(&dirs.data_dir)
            .map_err(|e| format!("failed to create data_dir: {e}"))?;
        cordis_bundle::safe_fs::ensure_private_dir(&dirs.cache_dir)
            .map_err(|e| format!("failed to create cache_dir: {e}"))?;
        cordis_bundle::safe_fs::ensure_private_dir(&dirs.tmp_dir)
            .map_err(|e| format!("failed to create tmp_dir: {e}"))?;

        let dir_perms = if checker.is_domain_active("fs:write") {
            FsPerms::ReadWrite
        } else {
            FsPerms::ReadOnly
        };

        builder
            .preopened_dir(&dirs.data_dir, "/data", dir_perms)
            .map_err(|e| format!("failed to preopen /data: {e}"))?;
        builder
            .preopened_dir(&dirs.cache_dir, "/cache", dir_perms)
            .map_err(|e| format!("failed to preopen /cache: {e}"))?;
        builder
            .preopened_dir(&dirs.tmp_dir, "/tmp", dir_perms)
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

/// Evaluates whether a WASI socket operation to `addr` is permitted under `checker`
/// in `O(1)` with zero heap allocations.
pub fn check_wasi_socket_addr(
    checker: &PermissionChecker,
    addr: SocketAddr,
    addr_use: SocketAddrUse,
) -> bool {
    let grant = checker.grant();
    let canonical_addr_ip = canonicalize_ip_addr(addr.ip());

    let inbound_peer_allowed = || -> bool {
        checker.has_usable_listen_ip_grant()
            && (!is_non_public_ip(canonical_addr_ip) || grant.allow_private_listen())
            && !checker.is_outbound_ip_denied(canonical_addr_ip, Some(addr.port()))
    };

    match addr_use {
        SocketAddrUse::TcpAccept => inbound_peer_allowed(),
        SocketAddrUse::UdpReceive => {
            inbound_peer_allowed() || checker.allows_outbound_ip(canonical_addr_ip, addr.port())
        }
        SocketAddrUse::TcpBind | SocketAddrUse::UdpBind
            if canonical_addr_ip.is_unspecified() && addr.port() == 0 =>
        {
            checker.has_usable_outbound_ip_grant()
                || checker.allows_net_listen_ip(canonical_addr_ip, None)
        }
        SocketAddrUse::TcpBind | SocketAddrUse::TcpListen | SocketAddrUse::UdpBind => {
            let port = (addr.port() != 0).then_some(addr.port());
            checker.allows_net_listen_ip(canonical_addr_ip, port)
        }
        _ => checker.allows_outbound_ip(canonical_addr_ip, addr.port()),
    }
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
        checker.check_net_connect(NetConnectTarget {
            host: host_port,
            port: None,
            resolved_ip: Some(ip),
            is_https: None,
        })?;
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
            match state
                .checker
                .check_fs_path(std::path::Path::new(&path_str), FsAccessMode::Read)
            {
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

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::sandbox::ExecutorMetrics;
    use cordis_permissions::{
        PermissionEntitlements, PermissionGrant, PermissionPolicyConfig, PermissionPreset,
    };

    fn test_authority(allow: &[&str]) -> Arc<PluginAuthority> {
        let grant = PermissionGrant::compile(
            "org.example.wasiunit",
            &PermissionEntitlements::default(),
            None,
            &PermissionPolicyConfig {
                preset: PermissionPreset::Restricted,
                allow: allow.iter().copied().map(str::to_owned).collect(),
                ..Default::default()
            },
            None,
        )
        .expect("compile test authority");
        Arc::new(PluginAuthority::from_grant(grant))
    }

    #[test]
    fn authority_capability_and_descriptor_permissions_json_contracts_hold() {
        let auth = test_authority(&["fs:read", "service:call:svc.ok", "event:emit"]);
        assert!(check_domain_authority_capability(&auth, "fs:read"));
        assert!(!check_domain_authority_capability(&auth, "fs:write"));
        assert!(check_scoped_authority_capability(
            &auth,
            "service:call",
            "svc.ok"
        ));
        assert!(!check_scoped_authority_capability(
            &auth,
            "service:call",
            "svc.no"
        ));
        assert!(!check_scoped_authority_capability(
            &auth,
            "service:call",
            "*"
        ));

        let metrics = ExecutorMetrics::new();
        assert_eq!(
            validate_descriptor_permissions_json(&auth, Some(&metrics), "   "),
            Ok(())
        );
        assert_eq!(
            validate_descriptor_permissions_json(
                &auth,
                Some(&metrics),
                r#"["event:emit", {"name":"service:call","scope":"svc.ok"}, {"name":"fs:read","scope":null}]"#,
            ),
            Ok(())
        );
        assert_eq!(metrics.snapshot().permission_denials_total, 0);

        assert_eq!(
            validate_descriptor_permissions_json(&auth, Some(&metrics), r#"["sys:exec:rm"]"#),
            Err(DescriptorPermissionError::Denied {
                name: "sys:exec:rm".to_owned(),
                scope: String::new(),
            })
        );
        assert_eq!(metrics.snapshot().permission_denials_total, 1);

        assert_eq!(
            validate_descriptor_permissions_json(
                &auth,
                Some(&metrics),
                r#"[{"name":"service:call","scope":"svc.no"}]"#,
            ),
            Err(DescriptorPermissionError::Denied {
                name: "service:call".to_owned(),
                scope: "svc.no".to_owned(),
            })
        );
        assert_eq!(metrics.snapshot().permission_denials_total, 2);

        assert_eq!(
            validate_descriptor_permissions_json(
                &auth,
                Some(&metrics),
                r#"{"schema_version":1,"defines":[],"required":[],"optional":[{"domain":"env.read","targets":["SECRET"]}]}"#,
            ),
            Ok(())
        );
        assert!(matches!(
            validate_descriptor_permissions_json(
                &auth,
                Some(&metrics),
                r#"{"schema_version":1,"required":[{"domain":"env.read","targets":["SECRET"]}]}"#,
            ),
            Err(DescriptorPermissionError::Denied { .. })
        ));
        assert_eq!(metrics.snapshot().permission_denials_total, 3);

        for bad_json in [
            "{bad",
            "42",
            "[123]",
            r#"[""]"#,
            r#"["  "]"#,
            r#"[{"name":"  "}]"#,
            r#"[{"name":"event:emit","scope":123}]"#,
            r#"{"schema_version":1,"unknown_field":[]}"#,
            r#"{"schema_version":2,"required":[]}"#,
        ] {
            assert!(
                matches!(
                    validate_descriptor_permissions_json(&auth, Some(&metrics), bad_json),
                    Err(DescriptorPermissionError::Invalid(_))
                ),
                "must reject malformed descriptor permissions_json: {bad_json}"
            );
        }

        let oversized = " ".repeat(MAX_DESCRIPTOR_PERMISSIONS_JSON_BYTES + 1);
        assert!(matches!(
            validate_descriptor_permissions_json(&auth, Some(&metrics), &oversized),
            Err(DescriptorPermissionError::Invalid(_))
        ));
    }
}
