//! Host-side caller permission context and scoped container directory hooks.
//!
//! Uses poll-scoped `Copy`, non-`Drop` thread-local pointer slots with stack
//! RAII restore guards (`ScopedTlsFuture`) so native `cdylib` plugins register
//! **zero** `__cxa_thread_atexit` TLS destructors on host worker threads.

use std::future::Future;

pub use crate::context::caller_tls::{
    CallerTlsState, HostCallerAuthority, LocalServiceHopFuture, TlsRestoreGuard,
    current_caller_tls_state, enter_local_service_hop_async, enter_local_service_hop_sync,
    with_caller_tls_state,
};
pub use cordis_permissions_contract::{
    CallerContext, CallerPermissionCheck, ContainerDirKind, ContainerDirs, FsAccessMode,
    FsScopeRule, LocalizedText, MAX_LOCALIZED_TEXT_CHARS, PERMISSIONS_SCHEMA_VERSION,
    PermissionDefinition, PermissionEntitlements, PermissionId, PermissionLevel,
    PermissionRequirement, RESERVED_PERMISSION_NAMESPACES, ScopedTlsFuture, current_caller_context,
    current_caller_has_permission, current_caller_plugin_id, current_container_dirs,
    is_reserved_permission_namespace, sanitize_localized_display,
    try_current_caller_has_permission, validate_custom_permission_id, validate_plugin_id,
    validate_relative_locales_path, with_caller_context, with_container_dirs,
    with_optional_caller_context,
};
use cordis_plugin_abi::v1::AbiStatusCode;

use crate::error::{PluginError, PluginResult};

/// Fail-closed guard used by `#[cordis_require_permission("...")]`.
pub fn ensure_caller_has_permission(permission_id: &str) -> PluginResult<()> {
    if current_caller_has_permission(permission_id) {
        Ok(())
    } else {
        Err(PluginError::with_status(
            AbiStatusCode::PermissionDenied,
            format!("caller lacks required permission `{permission_id}`"),
        ))
    }
}

/// Wraps `future` with the poll-scoped [`CallerContext`] captured from `ctx`
/// (or the active TLS caller context when `ctx` has no backend-stamped caller).
///
/// Always binds via [`ScopedTlsFuture`] on every poll so nested service calls
/// (`A -> B -> C`) and cross-thread future migration preserve the exact caller
/// identity and permission checker for `#[cordis_require_permission("...")]`.
pub fn with_optional_context_caller<'a, F: Future + Send + 'a>(
    ctx: Option<&crate::context::Context>,
    future: F,
) -> impl Future<Output = F::Output> + Send + 'a {
    let resolved = match ctx {
        Some(c) => c.capture_caller_context(),
        None => current_caller_context(),
    };
    with_optional_caller_context(resolved, future)
}
