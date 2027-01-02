//! Lifecycle and publication handles returned by [`Context`] methods.

use core::marker::PhantomData;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};

use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::WireCodec;

use crate::BoxFuture;
use crate::error::{EventError, PluginResult, ServiceError};
#[cfg(not(target_arch = "wasm32"))]
use crate::event::Routing;
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use crate::wasm_host::{
    WasmPluginRuntime, WasmRegistrationResource, WasmScopeResource, WasmServiceRealmResource,
};
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::stabby_v1::AbiHostContext;
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::v1::{AbiHandleKind, AbiOutcome};

use super::*;

pub(super) struct PublicationSlotState<T> {
    slot: Option<T>,
    removed: bool,
}

impl<T> PublicationSlotState<T> {
    pub(super) fn new(slot: T) -> Self {
        Self {
            slot: Some(slot),
            removed: false,
        }
    }

    fn mark_removed(&mut self) -> Option<T> {
        self.removed = true;
        self.slot.take()
    }
}

pub(super) enum PublicationBackend<S: CordisService> {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    Static {
        ctx: cordis_core::Context,
        slot: parking_lot::Mutex<PublicationSlotState<StaticPublicationSlot<S>>>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: AbiHostContext,
        instance: Arc<crate::sync_lock::FastMutex<Arc<S>>>,
        pub_id: crate::sync_lock::FastMutex<PublicationSlotState<u64>>,
    },
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    Wasm {
        runtime: Arc<WasmPluginRuntime>,
        instance: Arc<crate::sync_lock::FastMutex<Arc<S>>>,
        cb_id: crate::sync_lock::FastMutex<PublicationSlotState<u32>>,
    },
    _Phantom(PhantomData<S>),
}

/// Handle returned by [`Context::provide`] allowing atomic replacement (`set`)
/// or early withdrawal (`remove`) of a published service.
pub struct ServicePublicationHandle<S: CordisService> {
    pub(super) backend: PublicationBackend<S>,
}

impl<S: CordisService> ServicePublicationHandle<S> {
    /// Withdraws a static publication slot.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    fn cleanup_static_slot(slot: StaticPublicationSlot<S>) -> Result<(), ServiceError>
    where
        S: cordis_core::Service,
    {
        match slot {
            StaticPublicationSlot::Direct(pub_handle) => pub_handle.remove(),
            StaticPublicationSlot::Bridged(handle) => handle
                .remove()
                .map_err(|e| ServiceError::from_abi_error(S::SERVICE_NAME, e)),
        }
    }

    /// Replaces the published service instance with `service`.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub fn set(&self, service: S) -> Result<(), ServiceError>
    where
        S: cordis_core::Service,
    {
        match &self.backend {
            PublicationBackend::Static { ctx, slot } => {
                let mut state = slot.lock();
                if state.removed {
                    return Err(ServiceError::new("service publication was removed"));
                }
                match &state.slot {
                    Some(StaticPublicationSlot::Direct(existing)) => {
                        existing.set(Arc::new(service))
                    }
                    Some(StaticPublicationSlot::Bridged(existing)) => {
                        let svc_arc = Arc::new(service);
                        let req = build_static_provide_request(ctx, &svc_arc);
                        existing
                            .set(req)
                            .map_err(|e| ServiceError::from_abi_error(S::SERVICE_NAME, e))
                    }
                    None => {
                        let next = provide_static_slot(ctx, service)?;
                        state.slot = Some(next);
                        Ok(())
                    }
                }
            }
            PublicationBackend::Stabby {
                instance, pub_id, ..
            } => {
                let old = {
                    let state = pub_id.lock();
                    if state.removed {
                        return Err(ServiceError::new("service publication was removed"));
                    }
                    core::mem::replace(&mut *instance.lock(), Arc::new(service))
                };
                drop(old);
                Ok(())
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            PublicationBackend::Wasm {
                instance, cb_id, ..
            } => {
                let old = {
                    let state = cb_id.lock();
                    if state.removed {
                        return Err(ServiceError::new("service publication was removed"));
                    }
                    core::mem::replace(&mut *instance.lock(), Arc::new(service))
                };
                drop(old);
                Ok(())
            }
            PublicationBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Replaces the published service instance with `service` (non-`host-static` build).
    #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
    pub fn set(&self, service: S) -> Result<(), ServiceError> {
        match &self.backend {
            #[cfg(not(target_arch = "wasm32"))]
            PublicationBackend::Stabby {
                instance, pub_id, ..
            } => {
                let old = {
                    let state = pub_id.lock();
                    if state.removed {
                        return Err(ServiceError::new("service publication was removed"));
                    }
                    core::mem::replace(&mut *instance.lock(), Arc::new(service))
                };
                drop(old);
                Ok(())
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            PublicationBackend::Wasm {
                instance, cb_id, ..
            } => {
                let old = {
                    let state = cb_id.lock();
                    if state.removed {
                        return Err(ServiceError::new("service publication was removed"));
                    }
                    core::mem::replace(&mut *instance.lock(), Arc::new(service))
                };
                drop(old);
                Ok(())
            }
            PublicationBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Idempotently withdraws this service publication.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub fn remove(&self) -> Result<(), ServiceError>
    where
        S: cordis_core::Service,
    {
        match &self.backend {
            PublicationBackend::Static { slot, .. } => {
                let prev = slot.lock().mark_removed();
                if let Some(prev) = prev {
                    Self::cleanup_static_slot(prev)?;
                }
                Ok(())
            }
            PublicationBackend::Stabby { host, pub_id, .. } => {
                let prev_id = pub_id.lock().mark_removed();
                if let Some(id) = prev_id {
                    unpublish_stabby_service(host, id)?;
                }
                Ok(())
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            PublicationBackend::Wasm { runtime, cb_id, .. } => {
                let old_id = cb_id.lock().mark_removed();
                if let Some(old_id) = old_id
                    && let Some(reg) = runtime.take_service_registration(old_id)
                {
                    reg.unregister()
                        .map_err(|e| ServiceError::from_plugin_error(S::SERVICE_NAME, e))?;
                }
                Ok(())
            }
            PublicationBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Idempotently withdraws this service publication (non-`host-static` build).
    #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
    pub fn remove(&self) -> Result<(), ServiceError> {
        match &self.backend {
            #[cfg(not(target_arch = "wasm32"))]
            PublicationBackend::Stabby { host, pub_id, .. } => {
                let prev_id = pub_id.lock().mark_removed();
                if let Some(id) = prev_id {
                    unpublish_stabby_service(host, id)?;
                }
                Ok(())
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            PublicationBackend::Wasm { runtime, cb_id, .. } => {
                let old_id = cb_id.lock().mark_removed();
                if let Some(old_id) = old_id
                    && let Some(reg) = runtime.take_service_registration(old_id)
                {
                    reg.unregister()
                        .map_err(|e| ServiceError::from_plugin_error(S::SERVICE_NAME, e))?;
                }
                Ok(())
            }
            PublicationBackend::_Phantom(_) => unreachable!(),
        }
    }
}

// ---------------------------------------------------------------------------
// ServiceRealmHandle & ScopeHandle
// ---------------------------------------------------------------------------

pub(super) enum RealmBackend {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    Static(cordis_core::ServiceRealm),
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: AbiHostContext,
        handle_id: u64,
    },
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    Wasm(WasmServiceRealmResource),
}

/// Handle representing an isolated Cordis service realm.
#[derive(Clone)]
pub struct ServiceRealmHandle {
    pub(super) inner: Arc<RealmBackend>,
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn same_stabby_generation(a: &AbiHostContext, b: &AbiHostContext) -> bool {
    match (a.generation(), b.generation()) {
        (AbiOutcome::Ok(ga), AbiOutcome::Ok(gb)) => ga != 0 && ga == gb,
        _ => false,
    }
}

impl Drop for RealmBackend {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Self::Stabby { host, handle_id } = self
            && !host.is_null()
        {
            // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
            let vt = unsafe { &*host.vtable() };
            (vt.drop_handle)(host.host_data(), AbiHandleKind::ServiceRealm, *handle_id);
        }
    }
}

pub(super) enum ScopeBackend {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    Static(cordis_core::Scope),
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: AbiHostContext,
        handle_id: u64,
    },
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    Wasm(WasmScopeResource),
}

/// Handle representing a Cordis event scope.
#[derive(Clone)]
pub struct ScopeHandle {
    pub(super) inner: Arc<ScopeBackend>,
}

impl core::fmt::Debug for ScopeHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ScopeHandle").finish_non_exhaustive()
    }
}

impl ScopeHandle {
    /// Wraps a `cordis_core::Scope` on `host-static` builds.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    #[must_use]
    pub fn from_core(scope: cordis_core::Scope) -> Self {
        Self {
            inner: Arc::new(ScopeBackend::Static(scope)),
        }
    }

    /// Returns the underlying `cordis_core::Scope` if this is a static host scope.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    #[must_use]
    pub fn as_core(&self) -> Option<&cordis_core::Scope> {
        match self.inner.as_ref() {
            ScopeBackend::Static(s) => Some(s),
            _ => None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stabby_handle_for(&self, host: &AbiHostContext) -> Result<u64, EventError> {
        match self.inner.as_ref() {
            ScopeBackend::Stabby {
                host: scope_host,
                handle_id,
            } => {
                if same_stabby_generation(host, scope_host) {
                    Ok(*handle_id)
                } else {
                    Err(EventError::new(
                        "Routing::Scoped handle belongs to a different Stabby generation",
                    ))
                }
            }
            #[cfg(any(
                all(feature = "host-static", not(target_arch = "wasm32")),
                target_arch = "wasm32",
                feature = "wasm-guest-sim"
            ))]
            _ => Err(EventError::new(
                "Routing::Scoped handle does not belong to a Stabby Context",
            )),
        }
    }

    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    pub(super) fn wasm_scope(&self) -> Result<&WasmScopeResource, EventError> {
        match self.inner.as_ref() {
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ScopeBackend::Wasm(scope) => Ok(scope),
            #[cfg(not(target_arch = "wasm32"))]
            _ => Err(EventError::new(
                "Routing::Scoped handle does not belong to a Wasm Context",
            )),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn routing_to_stabby_target_scope(
    host: &AbiHostContext,
    routing: &Routing,
) -> Result<cordis_plugin_abi::stabby_v1::stabby::option::Option<u64>, EventError> {
    match routing {
        Routing::Unscoped => Ok(cordis_plugin_abi::stabby_v1::stabby::option::Option::None()),
        Routing::Scoped(scope) => scope
            .stabby_handle_for(host)
            .map(cordis_plugin_abi::stabby_v1::stabby::option::Option::Some),
    }
}

impl Drop for ScopeBackend {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Self::Stabby { host, handle_id } = self
            && !host.is_null()
        {
            // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
            let vt = unsafe { &*host.vtable() };
            (vt.drop_handle)(host.host_data(), AbiHandleKind::Scope, *handle_id);
        }
    }
}

// ---------------------------------------------------------------------------
// Target-gated TaskHandle<T> (zero tokio on wasm32)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
pub(super) enum TaskCancel {
    #[cfg(feature = "host-static")]
    Tokio {
        abort: tokio::task::AbortHandle,
        effect_reg:
            Arc<crate::sync_lock::FastMutex<Option<cordis_core::effect::EffectRegistration>>>,
    },
    Stabby {
        flag: Arc<AtomicBool>,
        notify: Arc<tokio::sync::Notify>,
    },
}

/// Handle to a background task spawned via [`Context::spawn_task`].
///
/// On non-`wasm32` targets, supports awaiting the task's result (`join`) and
/// cooperative/abort cancellation (`abort`). On `wasm32`, holds zero `tokio`
/// state (`PhantomData<T>`).
#[cfg(not(target_arch = "wasm32"))]
pub struct TaskHandle<T> {
    pub(super) rx: tokio::sync::oneshot::Receiver<Option<T>>,
    pub(super) cancel: TaskCancel,
}

#[cfg(not(target_arch = "wasm32"))]
impl<T> TaskHandle<T> {
    /// Awaits completion of the spawned task, returning `None` if it was
    /// aborted or cancelled before producing a value.
    pub async fn join(self) -> Option<T> {
        self.rx.await.ok().flatten()
    }

    /// Requests cancellation of the spawned task.
    pub fn abort(&self) {
        match &self.cancel {
            #[cfg(feature = "host-static")]
            TaskCancel::Tokio { abort, effect_reg } => {
                abort.abort();
                if let Some(reg) = effect_reg.lock().take() {
                    reg.disarm();
                }
            }
            TaskCancel::Stabby { flag, notify } => {
                flag.store(true, Ordering::Release);
                notify.notify_waiters();
            }
        }
    }
}

/// Handle to a background task spawned via [`Context::spawn_task`] on `wasm32`.
#[cfg(target_arch = "wasm32")]
pub struct TaskHandle<T>(PhantomData<T>);

#[cfg(target_arch = "wasm32")]
impl<T> TaskHandle<T> {
    /// Awaits completion of the spawned task (always returns `None` on `wasm32`).
    pub async fn join(self) -> Option<T> {
        None
    }

    /// Requests cancellation of the spawned task (no-op on `wasm32`).
    pub fn abort(&self) {}
}

// ---------------------------------------------------------------------------
// Portable transport adapters for Stabby & Wasm
// ---------------------------------------------------------------------------

pub(super) enum EventSubscriptionBackend {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    Static(crate::sync_lock::FastMutex<Option<cordis_core::event::ListenerRegistration>>),
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: AbiHostContext,
        reg_id: crate::sync_lock::FastMutex<Option<u64>>,
    },
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    Wasm {
        runtime: Arc<WasmPluginRuntime>,
        cb_id: crate::sync_lock::FastMutex<Option<u32>>,
    },
}

/// Generation-scoped handle for a portable or prefix wire event subscription
/// registered via [`Context::on_portable`], [`Context::on_archived`], or
/// [`Context::on_wire_prefix`].
///
/// Like [`ServicePublicationHandle`] and `cordis_core::event::ListenerRegistration`,
/// dropping this handle is inert so subscriptions remain active for the plugin
/// generation until disposal. Call [`Self::unsubscribe`] to remove early.
pub(super) type WireReplyHandler = Arc<
    dyn Fn(WireCodec, AbiBytes) -> BoxFuture<'static, PluginResult<Option<(WireCodec, AbiBytes)>>>
        + Send
        + Sync,
>;

/// Continuation handle passed to [`Context::on_portable_around`] middleware.
pub struct PortableNext<T> {
    pub(super) invoke: Box<dyn FnOnce(T) -> BoxFuture<'static, PluginResult<T>> + Send>,
}

impl<T> PortableNext<T> {
    /// Invokes the next middleware or terminal handler in the portable waterfall.
    pub async fn call(self, value: T) -> PluginResult<T> {
        (self.invoke)(value).await
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub(super) fn listener_options_to_abi_flags(opts: crate::event::ListenerOptions) -> u8 {
    let mut flags = 0u8;
    if opts.is_global() {
        flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_GLOBAL;
    }
    if opts.is_prepend() {
        flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_PREPEND;
    }
    if opts.is_once() {
        flags |= cordis_plugin_abi::c_abi_v1::LISTENER_FLAG_ONCE;
    }
    flags
}

/// Handle representing an active event listener subscription.
pub struct EventSubscription {
    pub(super) backend: EventSubscriptionBackend,
}

impl EventSubscription {
    /// Unsubscribes this listener early across Static, Stabby `cdylib`, and Wasm contexts.
    pub fn unsubscribe(&self) -> Result<(), EventError> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            EventSubscriptionBackend::Static(slot) => {
                let reg = slot.lock().take();
                if let Some(reg) = reg {
                    reg.remove();
                }
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            EventSubscriptionBackend::Stabby { host, reg_id } => {
                let id = reg_id.lock().take();
                if let Some(id) = id {
                    if host.is_null() {
                        return Err(EventError::new("null Stabby host context"));
                    }
                    // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                    let vt = unsafe { &*host.vtable() };
                    match (vt.unregister_event)(host.host_data(), id) {
                        AbiOutcome::Ok(()) => {}
                        AbiOutcome::Err(e) => {
                            let e = e.ensure_host_owned();
                            return Err(EventError::from_abi_error("", e));
                        }
                        AbiOutcome::Panicked(diag) => {
                            let diag = diag.ensure_host_owned();
                            return Err(EventError::new(format!(
                                "host unregister_event panicked: {}",
                                diag.as_str()
                            )));
                        }
                    }
                }
                Ok(())
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            EventSubscriptionBackend::Wasm { runtime, cb_id } => {
                let id = cb_id.lock().take();
                if let Some(id) = id
                    && let Some(reg) = runtime.take_event_registration(id)
                {
                    reg.unregister()
                        .map_err(|e| EventError::new(e.to_string()))?;
                }
                Ok(())
            }
        }
    }

    /// Returns the host registration ID on Stabby backends (`None` on Static/Wasm).
    #[must_use]
    pub fn stabby_registration_id(&self) -> Option<u64> {
        match &self.backend {
            #[cfg(not(target_arch = "wasm32"))]
            EventSubscriptionBackend::Stabby { reg_id, .. } => *reg_id.lock(),
            #[cfg(any(
                all(feature = "host-static", not(target_arch = "wasm32")),
                target_arch = "wasm32",
                feature = "wasm-guest-sim"
            ))]
            _ => None,
        }
    }
}

pub(super) enum DynamicServiceBackend {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    Static(parking_lot::Mutex<Option<cordis_plugin_abi::core_bridge::BridgedPublicationHandle>>),
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: AbiHostContext,
        pub_id: crate::sync_lock::FastMutex<Option<u64>>,
    },
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    Wasm {
        runtime: Arc<WasmPluginRuntime>,
        cb_id: crate::sync_lock::FastMutex<Option<u32>>,
        reg: crate::sync_lock::FastMutex<Option<WasmRegistrationResource>>,
    },
}

/// Handle returned by [`Context::provide_dynamic_portable`] allowing early
/// withdrawal (`remove`) or automatic unpublication on `Drop`.
pub struct DynamicServiceHandle {
    pub(super) service_name: String,
    pub(super) backend: DynamicServiceBackend,
}

impl DynamicServiceHandle {
    /// Idempotently withdraws the dynamic portable service publication.
    pub fn remove(&self) -> Result<(), ServiceError> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            DynamicServiceBackend::Static(slot) => {
                let handle = slot.lock().take();
                if let Some(handle) = handle {
                    handle
                        .remove()
                        .map_err(|e| ServiceError::from_abi_error(&self.service_name, e))?;
                }
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            DynamicServiceBackend::Stabby { host, pub_id } => {
                let Some(id) = pub_id.lock().take() else {
                    return Ok(());
                };
                if host.is_null() {
                    return Err(ServiceError::from_abi_error(
                        &self.service_name,
                        cordis_plugin_abi::v1::AbiError::unavailable("null AbiHostContext"),
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.unpublish_service)(host.host_data(), id) {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(ServiceError::from_abi_error(&self.service_name, e)),
                    AbiOutcome::Panicked(diag) => Err(ServiceError::new(format!(
                        "host unpublish_service panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            DynamicServiceBackend::Wasm {
                runtime,
                cb_id,
                reg,
            } => {
                let id = cb_id.lock().take();
                if let Some(id) = id {
                    runtime.unregister_service(id);
                }
                let r = reg.lock().take();
                if let Some(r) = r {
                    r.unregister()
                        .map_err(|e| ServiceError::from_plugin_error(&self.service_name, e))?;
                }
                Ok(())
            }
        }
    }
}

impl Drop for DynamicServiceHandle {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}
