//! Host-side caller permission context and scoped container directory hooks.
//!
//! Uses poll-scoped `Copy`, non-`Drop` thread-local pointer slots with stack
//! RAII restore guards (`ScopedTlsFuture`) so native `cdylib` plugins register
//! **zero** `__cxa_thread_atexit` TLS destructors on host worker threads.

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::thread::LocalKey;

pub use cordis_permissions_contract::{
    CallerPermissionCheck, ContainerDirKind, ContainerDirs, FsAccessMode, FsScopeRule,
    LocalizedText, MAX_LOCALIZED_TEXT_CHARS, PERMISSIONS_SCHEMA_VERSION, PermissionDefinition,
    PermissionEntitlements, PermissionId, PermissionLevel, PermissionRequirement,
    RESERVED_PERMISSION_NAMESPACES, is_reserved_permission_namespace, sanitize_localized_display,
    validate_custom_permission_id, validate_plugin_id, validate_relative_locales_path,
};
use cordis_plugin_abi::v1::AbiStatusCode;

use crate::error::{PluginError, PluginResult};

/// Caller identity and permission checker bound to the current async service
/// invocation task.
#[derive(Clone)]
pub struct CallerContext {
    /// Canonical plugin ID of the caller.
    pub plugin_id: String,
    /// Host permission checker backing `ctx.caller_has_permission(...)`.
    pub checker: Arc<dyn CallerPermissionCheck>,
}

// Pure Copy, non-Drop TLS cells -> zero `__cxa_thread_atexit` destructors!
thread_local! {
    static ACTIVE_CALLER: Cell<Option<NonNull<CallerContext>>> = const { Cell::new(None) };
    static ACTIVE_CONTAINER_DIRS: Cell<Option<NonNull<ContainerDirs>>> = const { Cell::new(None) };
}

struct TlsRestoreGuard<V: Copy + 'static> {
    key: &'static LocalKey<Cell<Option<V>>>,
    prev: Option<V>,
}

impl<V: Copy + 'static> TlsRestoreGuard<V> {
    #[inline]
    fn enter(key: &'static LocalKey<Cell<Option<V>>>, value: Option<V>) -> Self {
        let prev = key.with(|cell| cell.replace(value));
        Self { key, prev }
    }
}

impl<V: Copy + 'static> Drop for TlsRestoreGuard<V> {
    #[inline]
    fn drop(&mut self) {
        self.key.with(|cell| cell.set(self.prev));
    }
}

/// Future wrapper that binds a `Copy` pointer to an owned value inside a
/// non-`Drop` TLS cell for the duration of each `poll()`.
pub struct ScopedTlsFuture<T: 'static, F> {
    key: &'static LocalKey<Cell<Option<NonNull<T>>>>,
    value: Box<T>,
    inner: F,
}

// SAFETY: `value` is a `Box<T>` where `T: Send + Sync` and is never aliased mutably.
unsafe impl<T: Send + Sync + 'static, F: Send> Send for ScopedTlsFuture<T, F> {}

impl<T: 'static, F: Future> Future for ScopedTlsFuture<T, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // SAFETY: `value` is heap-allocated inside `Box<T>` (stable address) and
        // `inner` is structurally pinned.
        let this = unsafe { self.get_unchecked_mut() };
        let ptr = NonNull::from(&*this.value);
        let _guard = TlsRestoreGuard::enter(this.key, Some(ptr));
        let inner = unsafe { Pin::new_unchecked(&mut this.inner) };
        inner.poll(cx)
    }
}

/// Future wrapper that binds either `Some(&value)` or `None` (explicitly
/// clearing any outer TLS value) inside a non-`Drop` TLS cell for each `poll()`.
struct ScopedOptionalTlsFuture<T: 'static, F> {
    key: &'static LocalKey<Cell<Option<NonNull<T>>>>,
    value: Option<Box<T>>,
    inner: F,
}

// SAFETY: `value` is an `Option<Box<T>>` where `T: Send + Sync` and is never aliased mutably.
unsafe impl<T: Send + Sync + 'static, F: Send> Send for ScopedOptionalTlsFuture<T, F> {}

impl<T: 'static, F: Future> Future for ScopedOptionalTlsFuture<T, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // SAFETY: `value` is heap-allocated inside `Box<T>` (stable address) and
        // `inner` is structurally pinned.
        let this = unsafe { self.get_unchecked_mut() };
        let ptr = this.value.as_deref().map(NonNull::from);
        let _guard = TlsRestoreGuard::enter(this.key, ptr);
        let inner = unsafe { Pin::new_unchecked(&mut this.inner) };
        inner.poll(cx)
    }
}

/// Executes `future` with `caller` bound as the active caller context.
pub fn with_caller_context<F: Future>(
    caller: CallerContext,
    future: F,
) -> impl Future<Output = F::Output> {
    ScopedTlsFuture {
        key: &ACTIVE_CALLER,
        value: Box::new(caller),
        inner: future,
    }
}

/// Executes `future` with `caller` bound on every poll, explicitly clearing
/// `ACTIVE_CALLER` to `None` during polling when `caller` is `None` (fail-closed
/// against nested unattributed calls inheriting an enclosing caller's TLS).
pub fn with_optional_caller_context<F: Future>(
    caller: Option<CallerContext>,
    future: F,
) -> impl Future<Output = F::Output> {
    ScopedOptionalTlsFuture {
        key: &ACTIVE_CALLER,
        value: caller.map(Box::new),
        inner: future,
    }
}

/// Executes `future` with `dirs` bound as the active plugin container directories.
pub fn with_container_dirs<F: Future>(
    dirs: ContainerDirs,
    future: F,
) -> impl Future<Output = F::Output> {
    ScopedTlsFuture {
        key: &ACTIVE_CONTAINER_DIRS,
        value: Box::new(dirs),
        inner: future,
    }
}

/// Returns a clone of the active host-stamped [`CallerContext`], preserving
/// both the caller plugin ID and its [`CallerPermissionCheck`] backend.
#[must_use]
pub fn current_caller_context() -> Option<CallerContext> {
    ACTIVE_CALLER.with(|cell| {
        cell.get()
            // SAFETY: Pointer is valid for the duration of the enclosing poll/call.
            .map(|ptr| unsafe { ptr.as_ref().clone() })
    })
}

/// Returns the active host-stamped caller plugin ID if inside a caller-attributed call.
#[must_use]
pub fn current_caller_plugin_id() -> Option<String> {
    ACTIVE_CALLER.with(|cell| {
        cell.get()
            // SAFETY: Pointer is valid for the duration of the enclosing poll/call.
            .map(|ptr| unsafe { ptr.as_ref().plugin_id.clone() })
    })
}

/// Returns `Some(allowed)` when an active TLS caller context is bound, or `None`
/// when no TLS caller override is active.
#[must_use]
pub(crate) fn try_current_caller_has_permission(permission_id: &str) -> Option<bool> {
    ACTIVE_CALLER.with(|cell| {
        cell.get().map(|ptr| {
            // SAFETY: Pointer is valid for the duration of the enclosing poll/call.
            let ctx = unsafe { ptr.as_ref() };
            ctx.checker.has_permission(&ctx.plugin_id, permission_id)
        })
    })
}

/// Returns `true` if the active host-stamped caller holds `permission_id` (fail-closed).
#[must_use]
pub fn current_caller_has_permission(permission_id: &str) -> bool {
    try_current_caller_has_permission(permission_id).unwrap_or(false)
}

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

/// Returns the active plugin's scoped container directories, if mounted.
#[must_use]
pub fn current_container_dirs() -> Option<ContainerDirs> {
    ACTIVE_CONTAINER_DIRS.with(|cell| {
        cell.get()
            // SAFETY: Pointer is valid for the duration of the enclosing poll/call.
            .map(|ptr| unsafe { ptr.as_ref().clone() })
    })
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
) -> crate::BoxFuture<'a, F::Output> {
    let caller = match ctx {
        Some(ctx) => ctx.capture_caller_context(),
        None => current_caller_context(),
    };
    Box::pin(with_optional_caller_context(caller, future))
}
