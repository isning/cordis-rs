//! Host-side caller permission context and scoped container directory hooks.
//!
//! These helpers propagate `caller_plugin_id`, custom permission checks, and
//! scoped container directories (`data_dir`, `cache_dir`, `tmp_dir`) across
//! async service calls using poll-scoped `Copy`, non-`Drop` thread-local slots
//! (`ScopedTlsFuture`) with stack RAII restore guards — registering zero
//! `__cxa_thread_atexit` TLS destructors on host Tokio worker threads.

use std::cell::Cell;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::thread::LocalKey;

pub use cordis_plugin_abi::v1::{
    AbiStatusCode, ContainerDirKind, LocalizedText, PermissionDefinition, PermissionEntitlements,
    PermissionLevel, PermissionRequirement, validate_plugin_id,
};

use crate::PluginError;

/// Host-provided permission checker invoked when a service checks whether its
/// caller holds a custom or built-in permission.
pub trait CallerPermissionCheck: Send + Sync {
    /// Returns `true` if `caller_plugin_id` has been granted `permission_id`.
    fn has_permission(&self, caller_plugin_id: &str, permission_id: &str) -> bool;
}

/// Caller identity and permission checker bound to the current async service
/// invocation task.
#[derive(Clone)]
pub struct CallerContext {
    /// Canonical plugin ID of the caller.
    pub plugin_id: String,
    /// Host permission checker backing `ctx.caller_has_permission(...)`.
    pub checker: Arc<dyn CallerPermissionCheck>,
}

/// Scoped container directories allocated to the active plugin instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerDirs {
    /// Persistent plugin data directory (`data_dir`).
    pub data_dir: PathBuf,
    /// Regenerable cache directory (`cache_dir`).
    pub cache_dir: PathBuf,
    /// Ephemeral temporary directory (`tmp_dir`).
    pub tmp_dir: PathBuf,
}

impl ContainerDirs {
    /// Returns the path corresponding to `kind`.
    pub fn get(&self, kind: ContainerDirKind) -> &PathBuf {
        match kind {
            ContainerDirKind::Data => &self.data_dir,
            ContainerDirKind::Cache => &self.cache_dir,
            ContainerDirKind::Tmp => &self.tmp_dir,
        }
    }
}

/// Copy, non-Drop host-vtable permission check handle safe for `cdylib` TLS
/// without registering `__cxa_thread_atexit` destructors on host worker threads.
#[derive(Clone, Copy)]
pub struct RawHostPermissionCheck {
    host_data: usize,
    check_fn: extern "C" fn(*mut core::ffi::c_void, *const u8, usize) -> i32,
    #[cfg(not(target_arch = "wasm32"))]
    caller_id_fn: Option<
        extern "C" fn(*mut core::ffi::c_void) -> cordis_plugin_abi::stabby_v1::AbiBytesResult,
    >,
    clone_host: Option<extern "C" fn(*mut core::ffi::c_void) -> *mut core::ffi::c_void>,
    drop_host: Option<extern "C" fn(*mut core::ffi::c_void)>,
}

impl RawHostPermissionCheck {
    /// Creates a `RawHostPermissionCheck` from a host-vtable callback pair.
    ///
    /// Handles created without `clone_host`/`drop_host` keepalive hooks cannot
    /// be promoted to an [`OwnedHostPermissionCheck`] (which returns `None` to
    /// prevent dangling-pointer use-after-free).
    ///
    /// # Safety
    /// - `host_data` must remain valid for every invocation of `check_fn` while
    ///   this handle is active in task-local storage.
    /// - `check_fn` must be safe to call from any thread with `(host_data, ptr, len)`
    ///   where `(ptr, len)` is a valid UTF-8 byte slice.
    pub unsafe fn new(
        host_data: *mut core::ffi::c_void,
        check_fn: extern "C" fn(*mut core::ffi::c_void, *const u8, usize) -> i32,
    ) -> Self {
        Self {
            host_data: host_data as usize,
            check_fn,
            #[cfg(not(target_arch = "wasm32"))]
            caller_id_fn: None,
            clone_host: None,
            drop_host: None,
        }
    }

    /// Creates a `RawHostPermissionCheck` from an `AbiHostContext` including
    /// its `caller_plugin_id` and `clone_host`/`drop_host` keepalive hooks so
    /// service providers can retain the host handle beyond `apply()`.
    ///
    /// # Safety
    /// - `host.vtable` (when non-null) must point to a valid `'static`
    ///   `AbiHostVtable`.
    /// - `host.host_data` (when non-null) must be a valid host handle paired
    ///   with `host.vtable` and must remain alive for the entire duration this
    ///   handle is scoped (unless retained via [`OwnedHostPermissionCheck`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn from_host(host: &cordis_plugin_abi::stabby_v1::AbiHostContext) -> Option<Self> {
        if host.host_data.is_null() || host.vtable.is_null() {
            return None;
        }
        // SAFETY: Caller guarantees `host.vtable` points to a valid `'static` host vtable.
        let vt = unsafe { &*host.vtable };
        Some(Self {
            host_data: host.host_data as usize,
            check_fn: vt.caller_has_permission,
            caller_id_fn: Some(vt.caller_plugin_id),
            clone_host: Some(vt.clone_host),
            drop_host: Some(vt.drop_host),
        })
    }

    /// Returns the currently active `RawHostPermissionCheck` from poll-scoped
    /// thread-local storage, if any.
    pub fn current() -> Option<Self> {
        active_host_permission_check()
    }

    fn host_data_ptr(self) -> *mut core::ffi::c_void {
        self.host_data as *mut core::ffi::c_void
    }

    fn check(self, permission_id: &str) -> bool {
        (self.check_fn)(
            self.host_data_ptr(),
            permission_id.as_ptr(),
            permission_id.len(),
        ) == 1
    }

    fn caller_plugin_id(self) -> Option<String> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(caller_id_fn) = self.caller_id_fn {
            let ptr = self.host_data_ptr();
            if !ptr.is_null()
                && let cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { payload, .. } =
                    caller_id_fn(ptr)
                && let Ok(id) = String::from_utf8(payload.as_slice().to_vec())
                && !id.is_empty()
            {
                return Some(id);
            }
        }
        None
    }

    fn into_owned_guard(self) -> Option<OwnedHostPermissionCheck> {
        let clone_fn = self.clone_host?;
        let drop_fn = self.drop_host?;
        let ptr = self.host_data_ptr();
        if ptr.is_null() {
            return None;
        }
        let cloned_data = clone_fn(ptr);
        if cloned_data.is_null() {
            return None;
        }
        Some(OwnedHostPermissionCheck {
            raw: Self {
                host_data: cloned_data as usize,
                check_fn: self.check_fn,
                #[cfg(not(target_arch = "wasm32"))]
                caller_id_fn: self.caller_id_fn,
                clone_host: Some(clone_fn),
                drop_host: Some(drop_fn),
            },
        })
    }
}

/// Owned handle that retains a cloned host context handle so a captured
/// [`RawHostPermissionCheck`] remains valid for the entire lifetime of a
/// `#[cordis_service]` endpoint even after `apply()` returns.
///
/// Never stored in thread-local storage (only inside heap-allocated service
/// provider state), so it does not register `__cxa_thread_atexit` destructors.
pub struct OwnedHostPermissionCheck {
    raw: RawHostPermissionCheck,
}

// SAFETY: `raw.host_data` points to an `Arc`-backed `Send + Sync` host bridge
// and its function pointers are `'static` `extern "C"` host vtable entries.
unsafe impl Send for OwnedHostPermissionCheck {}
unsafe impl Sync for OwnedHostPermissionCheck {}

impl OwnedHostPermissionCheck {
    /// Captures the currently active [`RawHostPermissionCheck`], cloning the
    /// underlying host context handle when keepalive hooks are present.
    pub fn capture_current() -> Option<Self> {
        active_host_permission_check().and_then(RawHostPermissionCheck::into_owned_guard)
    }

    /// Promotes a [`RawHostPermissionCheck`] into an owned keepalive handle by
    /// cloning the underlying host context when keepalive hooks are present.
    pub fn from_raw(raw: RawHostPermissionCheck) -> Option<Self> {
        raw.into_owned_guard()
    }

    /// Clones this owned keepalive handle so an in-flight async invocation can
    /// retain the host context independently of the listener registration.
    pub fn clone_owned(&self) -> Option<Self> {
        self.raw.into_owned_guard()
    }

    /// Returns the `Copy` [`RawHostPermissionCheck`] handle for scoping calls.
    pub fn raw(&self) -> RawHostPermissionCheck {
        self.raw
    }
}

impl Drop for OwnedHostPermissionCheck {
    fn drop(&mut self) {
        let ptr = self.raw.host_data_ptr();
        self.raw.host_data = 0;
        if let Some(drop_fn) = self.raw.drop_host.take()
            && !ptr.is_null()
        {
            drop_fn(ptr);
        }
    }
}

/// Stack-allocated RAII guard that binds a `Copy`, non-`Drop` TLS cell for the
/// duration of a synchronous call or single `Future::poll()` invocation and
/// unconditionally restores the previous value on exit (including panics).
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

/// Poll-scoped future that binds a `Copy`, non-`Drop` pointer (`NonNull<T>`) to
/// a `const`-initialized thread-local `Cell<Option<NonNull<T>>>` strictly for
/// the duration of each `Future::poll()` call.
///
/// Unlike `tokio::task_local!`, this stores only a raw `Copy` pointer in TLS
/// and owns `value: T` inside the future itself, so zero `__cxa_thread_atexit`
/// TLS destructors are ever registered on host Tokio worker threads.
pub struct ScopedTlsFuture<T: 'static, Fut> {
    key: &'static LocalKey<Cell<Option<NonNull<T>>>>,
    value: T,
    future: Fut,
}

impl<T: 'static, Fut> ScopedTlsFuture<T, Fut> {
    /// Creates a poll-scoped future binding `&value` into `key` during each poll.
    #[inline]
    pub const fn new(
        key: &'static LocalKey<Cell<Option<NonNull<T>>>>,
        value: T,
        future: Fut,
    ) -> Self {
        Self { key, value, future }
    }
}

impl<T: 'static, Fut: Future> Future for ScopedTlsFuture<T, Fut> {
    type Output = Fut::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // SAFETY: `self.future` is structurally pinned and never moved out.
        // `self.value` is never moved while pinned and only shared `&T`
        // references are derived from the bound `NonNull<T>` strictly during
        // this synchronous `poll` frame before `_guard` restores the prior slot.
        let this = unsafe { self.get_unchecked_mut() };
        let ptr = NonNull::from(&this.value);
        let _guard = TlsRestoreGuard::enter(this.key, Some(ptr));
        let future = unsafe { Pin::new_unchecked(&mut this.future) };
        future.poll(cx)
    }
}

/// Poll-scoped future that binds a `Copy`, non-`Drop` value directly into a
/// `const`-initialized thread-local `Cell<Option<V>>` strictly during each
/// `Future::poll()` call.
pub struct ScopedCopyTlsFuture<V: Copy + 'static, Fut> {
    key: &'static LocalKey<Cell<Option<V>>>,
    value: V,
    future: Fut,
}

impl<V: Copy + 'static, Fut> ScopedCopyTlsFuture<V, Fut> {
    /// Creates a poll-scoped future binding `value` into `key` during each poll.
    #[inline]
    pub const fn new(key: &'static LocalKey<Cell<Option<V>>>, value: V, future: Fut) -> Self {
        Self { key, value, future }
    }
}

impl<V: Copy + 'static, Fut: Future> Future for ScopedCopyTlsFuture<V, Fut> {
    type Output = Fut::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // SAFETY: `self.future` is structurally pinned and never moved out.
        let this = unsafe { self.get_unchecked_mut() };
        let _guard = TlsRestoreGuard::enter(this.key, Some(this.value));
        let future = unsafe { Pin::new_unchecked(&mut this.future) };
        future.poll(cx)
    }
}

thread_local! {
    static ACTIVE_CALLER: Cell<Option<NonNull<CallerContext>>> = const { Cell::new(None) };
    static ACTIVE_HOST_PERMISSION_CHECK: Cell<Option<RawHostPermissionCheck>> =
        const { Cell::new(None) };
    static ACTIVE_CONTAINER_DIRS: Cell<Option<NonNull<ContainerDirs>>> = const { Cell::new(None) };
}

/// Returns the active host-vtable-backed [`RawHostPermissionCheck`] bound in
/// poll-scoped thread-local storage, if running inside a `Stabby` plugin
/// `apply()` or `#[cordis_service]` trampoline.
pub fn active_host_permission_check() -> Option<RawHostPermissionCheck> {
    ACTIVE_HOST_PERMISSION_CHECK.with(Cell::get)
}

/// Runs `future` with a host-vtable-backed caller permission checker bound in
/// poll-scoped TLS so `#[cordis_require_permission]` works identically inside
/// independently compiled `Stabby` (`cdylib`) plugins without registering TLS
/// destructors across `dlclose`.
pub fn with_host_permission_check<Fut>(
    checker: RawHostPermissionCheck,
    future: Fut,
) -> ScopedCopyTlsFuture<RawHostPermissionCheck, Fut>
where
    Fut: Future,
{
    ScopedCopyTlsFuture::new(&ACTIVE_HOST_PERMISSION_CHECK, checker, future)
}

/// Runs synchronous closure `f` with a host-vtable-backed caller permission
/// checker bound in thread-local storage so `#[cordis_require_permission]` works
/// in synchronous `#[cordis_service]` methods inside `cdylib` plugins.
pub fn with_host_permission_check_sync<R>(
    checker: RawHostPermissionCheck,
    f: impl FnOnce() -> R,
) -> R {
    let _guard = TlsRestoreGuard::enter(&ACTIVE_HOST_PERMISSION_CHECK, Some(checker));
    f()
}

/// Executes `future` with `caller` bound as the active caller context for
/// `ctx.caller_plugin_id()` and `ctx.caller_has_permission(...)`.
pub fn with_caller_context<Fut>(
    caller: CallerContext,
    future: Fut,
) -> ScopedTlsFuture<CallerContext, Fut>
where
    Fut: Future,
{
    ScopedTlsFuture::new(&ACTIVE_CALLER, caller, future)
}

/// Executes `future` with `dirs` bound as the active plugin's scoped container
/// directories (`data_dir`, `cache_dir`, `tmp_dir`).
pub fn with_container_dirs<Fut>(
    dirs: ContainerDirs,
    future: Fut,
) -> ScopedTlsFuture<ContainerDirs, Fut>
where
    Fut: Future,
{
    ScopedTlsFuture::new(&ACTIVE_CONTAINER_DIRS, dirs, future)
}

/// Returns the canonical plugin ID from poll-scoped `ACTIVE_CALLER` TLS, if set.
pub(crate) fn active_caller_plugin_id() -> Option<String> {
    ACTIVE_CALLER.with(|cell| {
        cell.get().map(|ptr| {
            // SAFETY: `ptr` is only bound while `ScopedTlsFuture::poll` owns
            // the live `CallerContext` on the active call stack.
            unsafe { ptr.as_ref().plugin_id.clone() }
        })
    })
}

/// Evaluates `permission_id` against poll-scoped `ACTIVE_CALLER` TLS, returning
/// `None` if no `ACTIVE_CALLER` frame is active.
pub(crate) fn active_caller_has_permission(permission_id: &str) -> Option<bool> {
    ACTIVE_CALLER.with(|cell| {
        cell.get().map(|ptr| {
            // SAFETY: `ptr` is only bound while `ScopedTlsFuture::poll` owns
            // the live `CallerContext` on the active call stack.
            let c = unsafe { ptr.as_ref() };
            c.checker.has_permission(&c.plugin_id, permission_id)
        })
    })
}

/// Builds the canonical `cordis/permission-denied` [`PluginError`] for a denied
/// caller permission check.
pub(crate) fn permission_denied_error(caller: Option<String>, permission_id: &str) -> PluginError {
    let caller = caller.unwrap_or_else(|| "<anonymous>".to_owned());
    PluginError::permission_denied(
        permission_id,
        format!("caller `{caller}` lacks required permission `{permission_id}`"),
    )
}

/// Returns the canonical plugin ID of the current caller, if running inside a
/// caller-attributed service invocation.
///
/// Checks poll-scoped `CallerContext` first and falls back to the
/// host-vtable-backed [`RawHostPermissionCheck`] in `cdylib` mode.
pub fn current_caller_plugin_id() -> Option<String> {
    if let Some(id) = active_caller_plugin_id() {
        return Some(id);
    }
    ACTIVE_HOST_PERMISSION_CHECK
        .with(Cell::get)
        .and_then(RawHostPermissionCheck::caller_plugin_id)
}

/// Returns `true` if the active caller holds `permission_id`.
///
/// Defaults to `false` (fail-closed) if called outside a caller-attributed
/// service invocation.
pub fn current_caller_has_permission(permission_id: &str) -> bool {
    if let Some(allowed) = active_caller_has_permission(permission_id) {
        return allowed;
    }
    ACTIVE_HOST_PERMISSION_CHECK
        .with(Cell::get)
        .is_some_and(|check| check.check(permission_id))
}

/// Asserts that the active caller holds `permission_id`, returning a structured
/// `cordis/permission-denied` [`PluginError`] otherwise.
pub fn require_caller_permission(permission_id: &str) -> Result<(), PluginError> {
    if current_caller_has_permission(permission_id) {
        Ok(())
    } else {
        Err(permission_denied_error(
            current_caller_plugin_id(),
            permission_id,
        ))
    }
}

/// Resolves a scoped container directory for the active plugin, if mounted.
pub fn current_container_dir(kind: ContainerDirKind) -> Option<PathBuf> {
    ACTIVE_CONTAINER_DIRS.with(|cell| {
        cell.get().map(|ptr| {
            // SAFETY: `ptr` is only bound while `ScopedTlsFuture::poll` owns
            // the live `ContainerDirs` on the active call stack.
            unsafe { ptr.as_ref().get(kind).clone() }
        })
    })
}

/// Lightweight JSON Schema Draft 2020-12 descriptor for a single config field.
pub trait ConfigFieldSchema {
    /// Emits the JSON Schema object for this field's type.
    fn field_schema() -> serde_json::Value;

    /// Returns `true` if the field is required (false for `Option<T>`).
    fn is_required() -> bool {
        true
    }
}

impl ConfigFieldSchema for String {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({ "type": "string" })
    }
}

impl ConfigFieldSchema for PathBuf {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({ "type": "string", "format": "path" })
    }
}

impl ConfigFieldSchema for bool {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({ "type": "boolean" })
    }
}

macro_rules! impl_int_schema {
    ($($ty:ty),* $(,)?) => {
        $(
            impl ConfigFieldSchema for $ty {
                fn field_schema() -> serde_json::Value {
                    serde_json::json!({ "type": "integer" })
                }
            }
        )*
    };
}

impl_int_schema!(u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize);

impl ConfigFieldSchema for f32 {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({ "type": "number" })
    }
}

impl ConfigFieldSchema for f64 {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({ "type": "number" })
    }
}

impl ConfigFieldSchema for serde_json::Value {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({})
    }
}

impl<T: ConfigFieldSchema> ConfigFieldSchema for Option<T> {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({
            "anyOf": [
                T::field_schema(),
                { "type": "null" }
            ]
        })
    }

    fn is_required() -> bool {
        false
    }
}

impl<T: ConfigFieldSchema> ConfigFieldSchema for Vec<T> {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "array",
            "items": T::field_schema(),
        })
    }
}

impl<V: ConfigFieldSchema> ConfigFieldSchema for std::collections::HashMap<String, V> {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": V::field_schema(),
        })
    }
}

impl<V: ConfigFieldSchema> ConfigFieldSchema for std::collections::BTreeMap<String, V> {
    fn field_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": V::field_schema(),
        })
    }
}
