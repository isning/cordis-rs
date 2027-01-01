//! Host-side caller authority and capability descriptor helpers backed by
//! `cordis-permissions` (zero-VM, no `wasmtime` dependency).

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use cordis_permissions::PluginAuthority;

/// Constructs a fail-closed, deny-all [`PluginAuthority`] without container
/// directories for executor definitions that have not been given an explicit
/// authority.
pub fn default_restricted_authority(plugin_id: &str) -> Arc<PluginAuthority> {
    Arc::new(PluginAuthority::restricted_deny_all(plugin_id, None))
}

/// Sentinel-free target-scoped capability check for `(domain, scope)`.
///
/// Rejects empty `domain`, empty `scope`, and any `'*'` wildcard character.
#[inline]
pub fn check_scoped_authority_capability(
    authority: &PluginAuthority,
    domain: &str,
    scope: &str,
) -> bool {
    authority.checker().check_domain_scope(domain, scope)
}

/// Sentinel-free domain-level probe for unscoped capabilities (e.g. `fs:read`
/// before reading `container_dir` or empty-prefix wire subscriptions).
#[inline]
pub fn check_domain_authority_capability(authority: &PluginAuthority, domain: &str) -> bool {
    authority.checker().is_domain_active(domain)
}

#[derive(Debug, PartialEq, Eq)]
pub enum DescriptorPermissionError {
    Invalid(String),
    Denied { name: String, scope: String },
}

/// Maximum allowed byte length of serialized plugin descriptor `permissions_json`.
pub const MAX_DESCRIPTOR_PERMISSIONS_JSON_BYTES: usize = 64 * 1024;

/// Validates a plugin descriptor's `permissions_json` (either a legacy JSON
/// capability array or a structured `PermissionEntitlements` object) against
/// `authority` without `"*"` wildcard sentinels, enforcing a `64 KiB` size cap.
pub fn validate_descriptor_permissions_json(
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

pub struct HostCallerGuard {
    prev: Option<NonNull<Arc<PluginAuthority>>>,
}

impl Drop for HostCallerGuard {
    #[inline]
    fn drop(&mut self) {
        ACTIVE_HOST_CALLER.with(|cell| cell.set(self.prev));
    }
}

#[inline]
pub fn enter_host_caller_authority(
    authority: Option<&Arc<PluginAuthority>>,
) -> HostCallerGuard {
    let prev = ACTIVE_HOST_CALLER.with(|cell| cell.replace(authority.map(NonNull::from)));
    HostCallerGuard { prev }
}

#[inline]
pub fn current_host_caller_authority() -> Option<Arc<PluginAuthority>> {
    ACTIVE_HOST_CALLER.with(|cell| {
        cell.get()
            // SAFETY: pointer is valid for the duration of the active HostCallerGuard/poll.
            .map(|ptr| Arc::clone(unsafe { ptr.as_ref() }))
    })
}

pub struct ScopedHostCallerFuture<F> {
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

pub fn with_host_caller_authority<F: Future>(
    authority: Option<Arc<PluginAuthority>>,
    inner: F,
) -> ScopedHostCallerFuture<F> {
    ScopedHostCallerFuture { authority, inner }
}
