//! Native Stabby v4 ABI helpers and unified [`Context`] dispatch methods.

use core::future::Future;
use core::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use cordis_permissions_contract::ContainerDirKind;
use cordis_plugin_abi::bytes::AbiBytes;
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::bytes::AbiStr;
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::v1::ContractFingerprint;
use cordis_plugin_abi::v1::{AbiStatusCode, CodecMask, LogLevel, WireCodec};
use rkyv::Archive;
use serde::{Deserialize, Serialize};

use crate::BoxFuture;
use crate::error::{EventError, PluginError, PluginResult, ServiceError};
use crate::event::{QueryOutcome, Routing, select_event_codec};
use crate::permissions::{
    current_caller_plugin_id, current_container_dirs, try_current_caller_has_permission,
};
use crate::portable_codec::{
    ArchivedView, PortableRkyvSerializer, decode_archived, decode_portable, decode_serde_portable,
    encode_portable, encode_serde_portable, mask_serde_codecs,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::portable_codec::{PortableDispatch, PortableTransport};
#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
use crate::stream::NativeBoundedQueue;
use crate::stream::{CordisStreamRx, CordisStreamTx};
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use crate::wasm_host::WasmEventRole;
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::stabby_v1::{
    AbiEnvelope, AbiHostContext, AbiOwnedPtr, AbiPortableServiceLane, AbiProvideServiceRequest,
    AbiRealmMapping,
};
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::v1::{AbiContainerDirKind, AbiOutcome};

use super::*;

#[cfg(not(target_arch = "wasm32"))]
struct StabbyPortableTransport {
    host: AbiHostContext,
}

#[cfg(not(target_arch = "wasm32"))]
impl PortableTransport for StabbyPortableTransport {
    fn invoke_raw_async(
        &self,
        service_name: &str,
        contract_fingerprint: ContractFingerprint,
        codec: WireCodec,
        method: &str,
        payload: AbiBytes,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>> {
        if self.host.is_null() {
            return Box::pin(async {
                Err(PluginError::with_status(
                    AbiStatusCode::Unavailable,
                    "null AbiHostContext",
                ))
            });
        }
        let service_name = AbiStr::from(service_name);
        let method = AbiStr::from(method);
        // SAFETY: Non-null `self.host.vtable()` points to a valid `'static` `AbiHostVtable`.
        let vt = unsafe { &*self.host.vtable() };
        let fut = (vt.call_portable_service)(
            self.host.host_data(),
            service_name,
            cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(contract_fingerprint),
            codec,
            method,
            payload,
        );
        Box::pin(async move {
            match fut.await {
                AbiOutcome::Ok(env) => Ok((env.codec, env.payload)),
                AbiOutcome::Err(e) => Err(PluginError::from(e)),
                AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                    "host call_portable_service panicked: {}",
                    diag.as_str()
                ))),
            }
        })
    }

    fn negotiate_codec(
        &self,
        service_name: &str,
        contract_fingerprint: ContractFingerprint,
    ) -> PluginResult<WireCodec> {
        self.negotiate_codec_with_mask(service_name, contract_fingerprint, CodecMask::ALL)
    }

    fn negotiate_codec_with_mask(
        &self,
        service_name: &str,
        _contract_fingerprint: ContractFingerprint,
        local_codecs: CodecMask,
    ) -> PluginResult<WireCodec> {
        if self.host.is_null() {
            return Err(PluginError::with_status(
                AbiStatusCode::Unavailable,
                "null AbiHostContext",
            ));
        }
        // SAFETY: Non-null `self.host.vtable()` points to a valid `'static` `AbiHostVtable`.
        let vt = unsafe { &*self.host.vtable() };
        let remote = match (vt.portable_service_codec_mask)(
            self.host.host_data(),
            AbiStr::from(service_name),
        ) {
            AbiOutcome::Ok(mask) => mask,
            AbiOutcome::Err(e) => return Err(PluginError::from(e)),
            AbiOutcome::Panicked(diag) => {
                return Err(PluginError::new(format!(
                    "host portable_service_codec_mask panicked: {}",
                    diag.as_str()
                )));
            }
        };
        if remote == CodecMask::EMPTY {
            return Err(PluginError::with_status(
                AbiStatusCode::NotFound,
                format!("service `{service_name}` not found"),
            ));
        }
        select_event_codec(local_codecs, remote).ok_or_else(|| {
            PluginError::with_status(
                AbiStatusCode::CodecUnsupported,
                format!("no mutually supported wire codec for service `{service_name}`"),
            )
        })
    }

    fn host_context(&self) -> Option<Context> {
        Some(Context::from_stabby(self.host.clone()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn build_swappable_portable_dispatch_parts<S: CordisService>(
    instance: &Arc<crate::sync_lock::FastMutex<Arc<S>>>,
    ctx: Context,
) -> (
    CodecMask,
    AbiOwnedPtr,
    Option<cordis_plugin_abi::stabby_v1::PortableDispatchFn>,
) {
    struct PortableState {
        ctx: Context,
        dispatch: Arc<dyn PortableDispatch>,
    }

    extern "C" fn dispatch_trampoline(
        state: *mut core::ffi::c_void,
        method: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> cordis_plugin_abi::future::AbiFuture<AbiEnvelope> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if state.is_null() {
                return cordis_plugin_abi::future::AbiFuture::err(
                    cordis_plugin_abi::v1::AbiError::invalid_arg("null portable service state"),
                );
            }
            // SAFETY: `state` was allocated via `AbiOwnedPtr::new(PortableState { ... })`.
            let st = unsafe { &*(state as *const PortableState) };
            if !st.dispatch.codec_mask().contains(codec) {
                return cordis_plugin_abi::future::AbiFuture::err(
                    cordis_plugin_abi::v1::AbiError::new(
                        AbiStatusCode::CodecUnsupported,
                        AbiStr::from_str_slice(AbiStatusCode::CodecUnsupported.default_code()),
                        AbiStr::from(format!(
                            "wire codec `{codec:?}` is not allowed by this service"
                        )),
                    ),
                );
            }
            let caller = st.ctx.capture_caller_context();
            let fut = st.dispatch.dispatch_portable_with_ctx(
                Some(&st.ctx),
                method.as_str().to_owned(),
                codec,
                payload,
            );
            cordis_plugin_abi::future::AbiFuture::new(async move {
                let outcome = crate::permissions::with_optional_caller_context(caller, fut).await;
                match outcome {
                    Ok(bytes) => AbiOutcome::Ok(AbiEnvelope::new(codec, bytes)),
                    Err(err) => AbiOutcome::Err(err.to_abi_error()),
                }
            })
        })) {
            Ok(fut) => fut,
            Err(payload) => {
                let msg = cordis_plugin_abi::future::normalize_and_drop_panic(payload);
                cordis_plugin_abi::future::AbiFuture::panicked(msg)
            }
        }
    }

    let current = Arc::clone(&*instance.lock());
    if let Some(disp) = current.as_portable_dispatch() {
        let mask = disp.codec_mask();
        struct SwappableArcDispatch<T: CordisService>(Arc<crate::sync_lock::FastMutex<Arc<T>>>);
        impl<T: CordisService> PortableDispatch for SwappableArcDispatch<T> {
            fn codec_mask(&self) -> CodecMask {
                T::PORTABLE_CODECS
            }
            fn dispatch_portable(
                &self,
                method: String,
                codec: WireCodec,
                payload: AbiBytes,
            ) -> BoxFuture<'static, PluginResult<AbiBytes>> {
                self.dispatch_portable_with_ctx(None, method, codec, payload)
            }
            fn dispatch_portable_with_ctx(
                &self,
                ctx: Option<&Context>,
                method: String,
                codec: WireCodec,
                payload: AbiBytes,
            ) -> BoxFuture<'static, PluginResult<AbiBytes>> {
                let svc = Arc::clone(&*self.0.lock());
                match svc.as_portable_dispatch() {
                    Some(d) => d.dispatch_portable_with_ctx(ctx, method, codec, payload),
                    None => Box::pin(async {
                        Err(PluginError::with_status(
                            AbiStatusCode::Unavailable,
                            "service does not support portable dispatch",
                        ))
                    }),
                }
            }
        }
        let st = PortableState {
            ctx,
            dispatch: Arc::new(SwappableArcDispatch(Arc::clone(instance))),
        };
        (mask, AbiOwnedPtr::new(st), Some(dispatch_trampoline as _))
    } else {
        (CodecMask::EMPTY, AbiOwnedPtr::null(), None)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn publish_stabby_service<S: CordisService>(
    host: &AbiHostContext,
    instance: &Arc<crate::sync_lock::FastMutex<Arc<S>>>,
) -> Result<u64, ServiceError> {
    if host.is_null() {
        return Err(ServiceError::new("null AbiHostContext"));
    }

    let (portable_mask, portable_state, portable_fn) =
        build_swappable_portable_dispatch_parts(instance, Context::from_stabby(host.clone()));

    let Some(portable_fn) = portable_fn else {
        return Err(ServiceError::new(format!(
            "service `{}` must be marked `#[cordis_service(portable)]` to publish across a cdylib boundary",
            S::SERVICE_NAME
        )));
    };

    // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
    let vt = unsafe { &*host.vtable() };

    match (vt.provide_service)(
        host.host_data(),
        AbiProvideServiceRequest {
            name: AbiStr::from(S::SERVICE_NAME),
            native_lane: cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
            portable_lane: cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                AbiPortableServiceLane {
                    contract_fingerprint:
                        cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                            S::CONTRACT_FINGERPRINT,
                        ),
                    codec_mask: portable_mask,
                    state: portable_state,
                    dispatch: portable_fn,
                },
            ),
        },
    ) {
        AbiOutcome::Ok(pub_id) => Ok(pub_id),
        AbiOutcome::Err(err) => Err(ServiceError::from_abi_error(S::SERVICE_NAME, err)),
        AbiOutcome::Panicked(diag) => Err(ServiceError::new(format!(
            "host provide_service panicked: {}",
            diag.as_str()
        ))),
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn unpublish_stabby_service(
    host: &AbiHostContext,
    pub_id: u64,
) -> Result<(), ServiceError> {
    if host.is_null() {
        return Err(ServiceError::new("null AbiHostContext"));
    }
    // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
    let vt = unsafe { &*host.vtable() };
    match (vt.unpublish_service)(host.host_data(), pub_id) {
        AbiOutcome::Ok(()) => Ok(()),
        AbiOutcome::Err(err) => Err(ServiceError::from_abi_error("", err)),
        AbiOutcome::Panicked(diag) => Err(ServiceError::new(format!(
            "host unpublish_service panicked: {}",
            diag.as_str()
        ))),
    }
}

impl Context {
    /// Wraps a `cordis_core::Context` (available with the `host-static` feature on non-`wasm32`).
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    #[must_use]
    pub fn from_core(ctx: cordis_core::Context) -> Self {
        Self {
            backend: ContextBackend::Static(ctx),
            container_dirs: current_container_dirs().map(Arc::new),
        }
    }

    /// Wraps a `cordis_core::Context` with explicit scoped `ContainerDirs` that persist
    /// across clones, `spawn_task`, and callbacks.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    #[must_use]
    pub fn from_core_with_container_dirs(
        ctx: cordis_core::Context,
        dirs: crate::permissions::ContainerDirs,
    ) -> Self {
        Self {
            backend: ContextBackend::Static(ctx),
            container_dirs: Some(Arc::new(dirs)),
        }
    }

    /// Returns a cloned [`Context`] with explicit scoped [`crate::permissions::ContainerDirs`] bound on the handle.
    #[must_use]
    pub fn with_bound_container_dirs(&self, dirs: crate::permissions::ContainerDirs) -> Self {
        Self {
            backend: self.backend.clone(),
            container_dirs: Some(Arc::new(dirs)),
        }
    }

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub(crate) fn core_context(&self) -> Option<&cordis_core::Context> {
        match &self.backend {
            ContextBackend::Static(ctx) => Some(ctx),
            _ => None,
        }
    }

    /// Returns the underlying `cordis_core::Context` if this is a static context.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    #[must_use]
    pub fn as_core(&self) -> Option<&cordis_core::Context> {
        match &self.backend {
            ContextBackend::Static(c) => Some(c),
            _ => None,
        }
    }

    /// Wraps a `stabby` [`AbiHostContext`] (non-`wasm32`).
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn from_stabby(host: AbiHostContext) -> Self {
        Self {
            backend: ContextBackend::Stabby(host),
            container_dirs: None,
        }
    }

    /// Returns the underlying [`AbiHostContext`] if this is a Stabby context.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn stabby_host_context(&self) -> Option<&AbiHostContext> {
        match &self.backend {
            ContextBackend::Stabby(h) => Some(h),
            #[cfg(any(
                all(feature = "host-static", not(target_arch = "wasm32")),
                target_arch = "wasm32",
                feature = "wasm-guest-sim"
            ))]
            _ => None,
        }
    }

    // Services
    // -----------------------------------------------------------------------

    /// Publishes a service implementation to this context's active realm.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub fn provide<S: CordisService + cordis_core::Service>(
        &self,
        service: S,
    ) -> Result<ServicePublicationHandle<S>, ServiceError> {
        match &self.backend {
            ContextBackend::Static(ctx) => {
                let slot = provide_static_slot(ctx, service)?;
                Ok(ServicePublicationHandle {
                    backend: PublicationBackend::Static {
                        ctx: ctx.clone(),
                        slot: parking_lot::Mutex::new(PublicationSlotState::new(slot)),
                    },
                })
            }
            ContextBackend::Stabby(host) => {
                let instance = Arc::new(crate::sync_lock::FastMutex::new(Arc::new(service)));
                let pub_id = publish_stabby_service(host, &instance)?;
                Ok(ServicePublicationHandle {
                    backend: PublicationBackend::Stabby {
                        host: host.clone(),
                        instance,
                        pub_id: crate::sync_lock::FastMutex::new(PublicationSlotState::new(pub_id)),
                    },
                })
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                let instance = Arc::new(crate::sync_lock::FastMutex::new(Arc::new(service)));
                let cb_id = publish_wasm_service(resource, runtime, &instance)?;
                Ok(ServicePublicationHandle {
                    backend: PublicationBackend::Wasm {
                        runtime: Arc::clone(runtime),
                        instance,
                        cb_id: crate::sync_lock::FastMutex::new(PublicationSlotState::new(cb_id)),
                    },
                })
            }
        }
    }

    /// Publishes a service implementation to this context's active realm (non-`host-static` build).
    #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
    pub fn provide<S: CordisService>(
        &self,
        service: S,
    ) -> Result<ServicePublicationHandle<S>, ServiceError> {
        match &self.backend {
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let instance = Arc::new(crate::sync_lock::FastMutex::new(Arc::new(service)));
                let pub_id = publish_stabby_service(host, &instance)?;
                Ok(ServicePublicationHandle {
                    backend: PublicationBackend::Stabby {
                        host: host.clone(),
                        instance,
                        pub_id: crate::sync_lock::FastMutex::new(PublicationSlotState::new(pub_id)),
                    },
                })
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                let instance = Arc::new(crate::sync_lock::FastMutex::new(Arc::new(service)));
                let cb_id = publish_wasm_service(resource, runtime, &instance)?;
                Ok(ServicePublicationHandle {
                    backend: PublicationBackend::Wasm {
                        runtime: Arc::clone(runtime),
                        instance,
                        cb_id: crate::sync_lock::FastMutex::new(PublicationSlotState::new(cb_id)),
                    },
                })
            }
        }
    }

    /// Resolves a service from this context's active realm.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub fn service<S: CordisService + cordis_core::Service>(&self) -> Result<Arc<S>, ServiceError> {
        match &self.backend {
            ContextBackend::Static(ctx) => match ctx.try_service::<S>() {
                Ok(svc) => Ok(svc),
                Err(static_err) => {
                    if let Ok(bridge) =
                        ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    {
                        let remote = bridge
                            .ops()
                            .portable_service_codec_mask(ctx, S::SERVICE_NAME)
                            .unwrap_or(CodecMask::EMPTY);
                        if remote != CodecMask::EMPTY {
                            if select_event_codec(S::PORTABLE_CODECS, remote).is_none() {
                                return Err(ServiceError::CodecUnsupported {
                                    service: S::SERVICE_NAME.to_owned(),
                                    detail: "no mutually supported wire codec".to_owned(),
                                });
                            }
                            let transport: Arc<dyn PortableTransport> =
                                Arc::new(StaticBridgePortableTransport {
                                    ctx: ctx.clone(),
                                    bridge,
                                });
                            if let Some(facade) = S::from_portable(transport) {
                                return Ok(facade);
                            }
                        }
                    }
                    match static_err {
                        cordis_core::service::ServiceLookupError::Unavailable { .. } => {
                            Err(ServiceError::NotFound {
                                service: S::SERVICE_NAME.to_owned(),
                            })
                        }
                        other => Err(ServiceError::new(other.to_string())),
                    }
                }
            },
            ContextBackend::Stabby(host) => self.resolve_stabby_service::<S>(host),
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                self.resolve_wasm_service::<S>(resource, runtime)
            }
        }
    }

    /// Resolves a service from this context's active realm (non-`host-static` build).
    #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
    pub fn service<S: CordisService>(&self) -> Result<Arc<S>, ServiceError> {
        match &self.backend {
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => self.resolve_stabby_service::<S>(host),
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                self.resolve_wasm_service::<S>(resource, runtime)
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn resolve_stabby_service<S: CordisService>(
        &self,
        host: &AbiHostContext,
    ) -> Result<Arc<S>, ServiceError> {
        if host.is_null() {
            return Err(ServiceError::new("null AbiHostContext"));
        }
        // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
        let vt = unsafe { &*host.vtable() };
        let remote =
            match (vt.portable_service_codec_mask)(host.host_data(), AbiStr::from(S::SERVICE_NAME))
            {
                AbiOutcome::Ok(mask) => mask,
                AbiOutcome::Err(err) if err.status == AbiStatusCode::NotFound => {
                    return Err(ServiceError::NotFound {
                        service: S::SERVICE_NAME.to_owned(),
                    });
                }
                AbiOutcome::Err(err) => {
                    return Err(ServiceError::from_abi_error(S::SERVICE_NAME, err));
                }
                AbiOutcome::Panicked(diag) => {
                    return Err(ServiceError::new(format!(
                        "host portable_service_codec_mask panicked: {}",
                        diag.as_str()
                    )));
                }
            };
        if remote == CodecMask::EMPTY {
            return Err(ServiceError::NotFound {
                service: S::SERVICE_NAME.to_owned(),
            });
        }
        if select_event_codec(S::PORTABLE_CODECS, remote).is_none() {
            return Err(ServiceError::CodecUnsupported {
                service: S::SERVICE_NAME.to_owned(),
                detail: "no mutually supported wire codec".to_owned(),
            });
        }
        let transport: Arc<dyn PortableTransport> =
            Arc::new(StabbyPortableTransport { host: host.clone() });
        S::from_portable(transport).ok_or_else(|| {
            ServiceError::new(format!(
                "service `{}` is not portable and cannot resolve non-portable Rust `Arc<S>` across a cdylib boundary",
                S::SERVICE_NAME
            ))
        })
    }

    /// Registers an asynchronous cleanup callback executed when this plugin
    /// context is disposed.
    pub fn effect<F, Fut>(&self, cleanup: F) -> PluginResult<()>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                ctx.effect(cleanup)
                    .map_err(|e| PluginError::new(e.to_string()))?;
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                type BoxedAsync = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;
                let boxed: BoxedAsync = Box::new(move || Box::pin(cleanup()));
                let state = AbiOwnedPtr::new(crate::sync_lock::FastMutex::new(Some(boxed)));
                extern "C" fn run_async_cleanup(
                    ptr: *mut core::ffi::c_void,
                ) -> cordis_plugin_abi::future::AbiFuture<()> {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if ptr.is_null() {
                            return cordis_plugin_abi::future::AbiFuture::ok(());
                        }
                        // SAFETY: `ptr` was allocated via `AbiOwnedPtr::new(FastMutex<Option<BoxedAsync>>)`.
                        let slot = unsafe {
                            &*(ptr as *const crate::sync_lock::FastMutex<Option<BoxedAsync>>)
                        };
                        let f = slot.lock().take();
                        match f {
                            Some(cb) => cordis_plugin_abi::future::AbiFuture::new(async move {
                                cb().await;
                                AbiOutcome::Ok(())
                            }),
                            None => cordis_plugin_abi::future::AbiFuture::ok(()),
                        }
                    })) {
                        Ok(fut) => fut,
                        Err(payload) => {
                            let msg = cordis_plugin_abi::future::normalize_and_drop_panic(payload);
                            cordis_plugin_abi::future::AbiFuture::panicked(msg)
                        }
                    }
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.register_async_effect)(host.host_data(), run_async_cleanup, state) {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host register_async_effect panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { runtime, .. } => {
                runtime.register_cleanup(Box::new(move || Box::pin(cleanup())));
                Ok(())
            }
        }
    }

    /// Registers a synchronous cleanup callback on the current Fiber generation.
    pub fn effect_sync<F>(&self, cleanup: F) -> PluginResult<()>
    where
        F: FnOnce() + Send + 'static,
    {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                ctx.effect_sync(cleanup)
                    .map_err(|e| PluginError::new(e.to_string()))?;
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                type BoxedSync = Box<dyn FnOnce() + Send>;
                let boxed: BoxedSync = Box::new(cleanup);
                let state = AbiOwnedPtr::new(crate::sync_lock::FastMutex::new(Some(boxed)));
                extern "C" fn run_sync_cleanup(ptr: *mut core::ffi::c_void) {
                    if ptr.is_null() {
                        return;
                    }
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            // SAFETY: `ptr` was allocated via `AbiOwnedPtr::new(FastMutex<Option<BoxedSync>>)`.
                            let slot = unsafe {
                                &*(ptr as *const crate::sync_lock::FastMutex<Option<BoxedSync>>)
                            };
                            let cb = slot.lock().take();
                            if let Some(cb) = cb {
                                cb();
                            }
                        }))
                    {
                        cordis_plugin_abi::future::drop_panic_payload(payload);
                    }
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.register_effect)(host.host_data(), run_sync_cleanup, state) {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host register_effect panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { runtime, .. } => {
                runtime.register_cleanup(Box::new(move || {
                    Box::pin(async move {
                        cleanup();
                    })
                }));
                Ok(())
            }
        }
    }

    /// Alias for [`Self::effect`].
    pub fn on_dispose<F, Fut>(&self, cleanup: F) -> PluginResult<()>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.effect(cleanup)
    }

    /// Alias for [`Self::effect_sync`].
    pub fn on_dispose_sync<F>(&self, cleanup: F) -> PluginResult<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.effect_sync(cleanup)
    }

    /// Spawns a generation-bound background task and returns a [`TaskHandle<T>`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn spawn_task<F, T>(&self, fut: F) -> PluginResult<TaskHandle<T>>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        match &self.backend {
            #[cfg(feature = "host-static")]
            ContextBackend::Static(ctx) => {
                struct DisarmTaskEffectOnDrop(
                    Arc<
                        crate::sync_lock::FastMutex<
                            Option<cordis_core::effect::EffectRegistration>,
                        >,
                    >,
                );
                impl Drop for DisarmTaskEffectOnDrop {
                    fn drop(&mut self) {
                        if let Some(reg) = self.0.lock().take() {
                            reg.disarm();
                        }
                    }
                }
                let effect_reg = Arc::new(crate::sync_lock::FastMutex::new(None));
                let effect_reg_in_task = Arc::clone(&effect_reg);
                let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
                let handle = tokio::spawn(async move {
                    let _disarm = DisarmTaskEffectOnDrop(effect_reg_in_task);
                    if start_rx.await.is_err() {
                        return;
                    }
                    let out = fut.await;
                    let _ = tx.send(Some(out));
                });
                let abort = handle.abort_handle();
                let reg = match ctx.effect(move || async move {
                    handle.abort();
                    let _ = handle.await;
                }) {
                    Ok(reg) => reg,
                    Err(e) => {
                        drop(start_tx);
                        abort.abort();
                        return Err(PluginError::new(e.to_string()));
                    }
                };
                *effect_reg.lock() = Some(reg);
                let _ = start_tx.send(());
                Ok(TaskHandle {
                    rx,
                    cancel: TaskCancel::Tokio { abort, effect_reg },
                })
            }
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel_notify = Arc::new(tokio::sync::Notify::new());
                let flag_in_fut = Arc::clone(&cancel_flag);
                let notify_in_fut = Arc::clone(&cancel_notify);
                let abi_fut = cordis_plugin_abi::future::AbiFuture::new(async move {
                    let notified = notify_in_fut.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if flag_in_fut.load(Ordering::Acquire) {
                        return AbiOutcome::Ok(());
                    }
                    tokio::select! {
                        biased;
                        () = &mut notified => {}
                        out = fut => {
                            let _ = tx.send(Some(out));
                        }
                    }
                    AbiOutcome::Ok(())
                });
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.spawn_task)(host.host_data(), abi_fut) {
                    AbiOutcome::Ok(()) => Ok(TaskHandle {
                        rx,
                        cancel: TaskCancel::Stabby {
                            flag: cancel_flag,
                            notify: cancel_notify,
                        },
                    }),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host spawn_task panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { .. } => Err(PluginError::with_status(
                AbiStatusCode::Unavailable,
                "WasmContextResource does not support native tokio spawn_task",
            )),
        }
    }

    /// Spawns a background task on `wasm32` (not supported across host boundary; returns `Unsupported`).
    #[cfg(target_arch = "wasm32")]
    pub fn spawn_task<F, T>(&self, _fut: F) -> PluginResult<TaskHandle<T>>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        Err(PluginError::with_status(
            AbiStatusCode::Unavailable,
            "background spawn_task is not supported on wasm32",
        ))
    }

    // -----------------------------------------------------------------------
    // Typed Events (Static `host-static` fast path + Portable wire fallback)
    // -----------------------------------------------------------------------

    /// Registers a typed event listener (`host-static` fast path).
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub fn on<E, L>(
        &self,
        listener: L,
    ) -> Result<cordis_core::event::ListenerRegistration, EventError>
    where
        E: cordis_core::event::Event,
        L: cordis_core::event::Listener<E>,
    {
        match &self.backend {
            ContextBackend::Static(ctx) => ctx
                .on::<E, L>(listener)
                .map_err(|e| EventError::new(e.to_string())),
            _ => Err(EventError::new(
                "typed `Context::on` requires a static host context; use portable event APIs across FFI",
            )),
        }
    }

    /// Registers a typed event listener with explicit [`crate::ListenerOptions`] (`host-static` fast path).
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub fn on_with<E, L>(
        &self,
        listener: L,
        options: crate::ListenerOptions,
    ) -> Result<cordis_core::event::ListenerRegistration, EventError>
    where
        E: cordis_core::event::Event,
        L: cordis_core::event::Listener<E>,
    {
        match &self.backend {
            ContextBackend::Static(ctx) => ctx
                .on_with::<E, L>(listener, options)
                .map_err(|e| EventError::new(e.to_string())),
            _ => Err(EventError::new(
                "typed `Context::on_with` requires a static host context; use portable event APIs across FFI",
            )),
        }
    }

    /// Emits a fire-and-forget typed event (`host-static` fast path).
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub async fn emit<E>(&self, routing: Routing, args: E::Args) -> Result<(), EventError>
    where
        E: cordis_core::event::Event,
        E::Args: Clone,
    {
        match &self.backend {
            ContextBackend::Static(ctx) => {
                let core_routing = routing.to_core_routing()?;
                ctx.emit::<E>(core_routing, args)
                    .await
                    .map_err(|e| EventError::new(e.to_string()))
            }
            _ => Err(EventError::new(
                "typed `Context::emit` requires a static host context; use `emit_portable` across FFI",
            )),
        }
    }

    /// Queries responders for a typed event (`host-static` fast path).
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub async fn query<E>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> Result<QueryOutcome<E::Output>, EventError>
    where
        E: cordis_core::event::Event,
        E::Args: Clone,
    {
        match &self.backend {
            ContextBackend::Static(ctx) => {
                let core_routing = routing.to_core_routing()?;
                ctx.query::<E>(core_routing, args)
                    .await
                    .map_err(|e| EventError::new(e.to_string()))
            }
            _ => Err(EventError::new(
                "typed `Context::query` requires a static host context; use `query_portable` across FFI",
            )),
        }
    }

    /// Runs a waterfall pipeline for a typed event (`host-static` fast path).
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub async fn waterfall<E, F, Fut, Err>(
        &self,
        routing: Routing,
        args: E::Args,
        terminal: F,
    ) -> Result<E::Output, EventError>
    where
        E: cordis_core::event::Event,
        F: FnOnce(E::Args) -> Fut + Send + 'static,
        Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
        Err: std::error::Error + Send + Sync + 'static,
    {
        match &self.backend {
            ContextBackend::Static(ctx) => {
                let core_routing = routing.to_core_routing()?;
                ctx.waterfall::<E, F, Fut, Err>(core_routing, args, terminal)
                    .await
                    .map_err(|e| EventError::new(e.to_string()))
            }
            _ => Err(EventError::new(
                "typed `Context::waterfall` requires a static host context; use `waterfall_portable` across FFI",
            )),
        }
    }

    /// Emits a portable event across FFI/Wasm with fail-closed codec negotiation
    /// and a single retry on `AbiStatusCode::CodecChanged` (`AP-24`).
    pub async fn emit_portable<T>(
        &self,
        event_name: &str,
        routing: Routing,
        args: &T,
        local_codecs: CodecMask,
    ) -> Result<(), EventError>
    where
        T: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
    {
        let origin_tag = ORIGIN_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                for attempt in 0..2u8 {
                    let core_routing = routing.to_core_routing()?;
                    let remote = CodecMask::from_bits(
                        ctx.event_wire_codec_mask(event_name, &core_routing).bits()
                            & CodecMask::ALL.bits(),
                    )
                    .unwrap_or(CodecMask::EMPTY);
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload =
                        encode_portable(codec, args).map_err(|e| EventError::new(e.to_string()))?;
                    let wire = cordis_core::event::OpaqueWirePayload {
                        codec: cordis_core::event::WireCodecId::from(codec),
                        bytes: cordis_core::event::WireBytes::Shared(Arc::from(payload.as_slice())),
                        origin_tag: Some(origin_tag),
                    };
                    match ctx.emit_wire(event_name, core_routing, wire).await {
                        Ok(()) => return Ok(()),
                        Err(cordis_core::event::DispatchError::WireCodecUnsupported { .. })
                            if attempt == 0 =>
                        {
                            continue;
                        }
                        Err(e) => {
                            return Err(EventError::from_plugin_error(
                                event_name,
                                PluginError::from(e),
                            ));
                        }
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("null AbiHostContext"));
                }
                let target_scope = routing_to_stabby_target_scope(host, &routing)?;
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                for attempt in 0..2u8 {
                    let remote = (vt.event_codec_mask)(
                        host.host_data(),
                        AbiStr::from(event_name),
                        target_scope.clone(),
                    );
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload =
                        encode_portable(codec, args).map_err(|e| EventError::new(e.to_string()))?;
                    match (vt.emit_event)(
                        host.host_data(),
                        AbiStr::from(event_name),
                        target_scope.clone(),
                        codec,
                        payload,
                        cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(origin_tag),
                    )
                    .await
                    {
                        AbiOutcome::Ok(()) => return Ok(()),
                        AbiOutcome::Err(e)
                            if e.status == AbiStatusCode::CodecChanged && attempt == 0 =>
                        {
                            continue;
                        }
                        AbiOutcome::Err(e) => {
                            return Err(EventError::from_abi_error(event_name, e));
                        }
                        AbiOutcome::Panicked(diag) => {
                            return Err(EventError::new(format!(
                                "host emit_event panicked: {}",
                                diag.as_str()
                            )));
                        }
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let target_scope = routing_to_wasm_target_scope(&routing)?;
                for attempt in 0..2u8 {
                    let remote = resource.ops().event_codec_mask(event_name, target_scope);
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload =
                        encode_portable(codec, args).map_err(|e| EventError::new(e.to_string()))?;
                    match resource.ops().emit_event(
                        event_name,
                        target_scope,
                        codec,
                        payload,
                        Some(origin_tag),
                    ) {
                        Ok(()) => return Ok(()),
                        Err(e)
                            if e.status_code() == AbiStatusCode::CodecChanged && attempt == 0 =>
                        {
                            continue;
                        }
                        Err(e) => return Err(EventError::from_plugin_error(event_name, e)),
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
        }
    }

    /// Queries a portable event across FFI/Wasm with fail-closed codec
    /// negotiation and a single retry on `AbiStatusCode::CodecChanged`.
    pub async fn query_portable<Args, Out>(
        &self,
        event_name: &str,
        routing: Routing,
        args: &Args,
        local_codecs: CodecMask,
    ) -> Result<QueryOutcome<Out>, EventError>
    where
        Args: Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
        Out: for<'de> Deserialize<'de> + Archive,
        Out::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            > + rkyv::Deserialize<Out, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
    {
        let origin_tag = ORIGIN_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                for attempt in 0..2u8 {
                    let core_routing = routing.to_core_routing()?;
                    let remote = CodecMask::from_bits(
                        ctx.event_wire_codec_mask(event_name, &core_routing).bits()
                            & CodecMask::ALL.bits(),
                    )
                    .unwrap_or(CodecMask::EMPTY);
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload =
                        encode_portable(codec, args).map_err(|e| EventError::new(e.to_string()))?;
                    let wire = cordis_core::event::OpaqueWirePayload {
                        codec: cordis_core::event::WireCodecId::from(codec),
                        bytes: cordis_core::event::WireBytes::Shared(Arc::from(payload.as_slice())),
                        origin_tag: Some(origin_tag),
                    };
                    match ctx.query_wire(event_name, core_routing, wire).await {
                        Ok(QueryOutcome::Answer(resp)) => {
                            let resp_codec = WireCodec::try_from(resp.codec)
                                .map_err(|_| EventError::new("invalid response wire codec"))?;
                            let resp_bytes = AbiBytes::from_slice(resp.bytes.as_slice());
                            let out: Out = decode_portable(resp_codec, &resp_bytes)
                                .map_err(|e| EventError::new(e.to_string()))?;
                            return Ok(QueryOutcome::Answer(out));
                        }
                        Ok(QueryOutcome::Miss) => return Ok(QueryOutcome::Miss),
                        Err(cordis_core::event::DispatchError::WireCodecUnsupported { .. })
                            if attempt == 0 =>
                        {
                            continue;
                        }
                        Err(e) => {
                            return Err(EventError::from_plugin_error(
                                event_name,
                                PluginError::from(e),
                            ));
                        }
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("null AbiHostContext"));
                }
                let target_scope = routing_to_stabby_target_scope(host, &routing)?;
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                for attempt in 0..2u8 {
                    let remote = (vt.event_codec_mask)(
                        host.host_data(),
                        AbiStr::from(event_name),
                        target_scope.clone(),
                    );
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload =
                        encode_portable(codec, args).map_err(|e| EventError::new(e.to_string()))?;
                    match (vt.query_event)(
                        host.host_data(),
                        AbiStr::from(event_name),
                        target_scope.clone(),
                        codec,
                        payload,
                        cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(origin_tag),
                    )
                    .await
                    {
                        AbiOutcome::Ok(opt) => match Option::<AbiEnvelope>::from(opt) {
                            Some(env) => {
                                let out: Out = decode_portable(env.codec, &env.payload)
                                    .map_err(|e| EventError::new(e.to_string()))?;
                                return Ok(QueryOutcome::Answer(out));
                            }
                            None => return Ok(QueryOutcome::Miss),
                        },
                        AbiOutcome::Err(e)
                            if e.status == AbiStatusCode::CodecChanged && attempt == 0 =>
                        {
                            continue;
                        }
                        AbiOutcome::Err(e) => {
                            return Err(EventError::from_abi_error(event_name, e));
                        }
                        AbiOutcome::Panicked(diag) => {
                            return Err(EventError::new(format!(
                                "host query_event panicked: {}",
                                diag.as_str()
                            )));
                        }
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let target_scope = routing_to_wasm_target_scope(&routing)?;
                for attempt in 0..2u8 {
                    let remote = resource.ops().event_codec_mask(event_name, target_scope);
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload =
                        encode_portable(codec, args).map_err(|e| EventError::new(e.to_string()))?;
                    match resource.ops().query_event(
                        event_name,
                        target_scope,
                        codec,
                        payload,
                        Some(origin_tag),
                    ) {
                        Ok(Some((resp_codec, resp_bytes))) => {
                            let out: Out = decode_portable(resp_codec, &resp_bytes)
                                .map_err(|e| EventError::new(e.to_string()))?;
                            return Ok(QueryOutcome::Answer(out));
                        }
                        Ok(None) => return Ok(QueryOutcome::Miss),
                        Err(e)
                            if e.status_code() == AbiStatusCode::CodecChanged && attempt == 0 =>
                        {
                            continue;
                        }
                        Err(e) => return Err(EventError::from_plugin_error(event_name, e)),
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
        }
    }

    /// Runs a portable waterfall pipeline (`Mapper` + `Around` listeners)
    /// across Static, Stabby, and Wasm contexts with fail-closed codec
    /// negotiation and a single retry on `AbiStatusCode::CodecChanged`.
    pub async fn waterfall_portable<T>(
        &self,
        event_name: &str,
        routing: Routing,
        value: &T,
        local_codecs: CodecMask,
    ) -> Result<T, EventError>
    where
        T: Serialize
            + for<'de> Deserialize<'de>
            + Archive
            + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
        T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
    {
        let origin_tag = ORIGIN_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                for attempt in 0..2u8 {
                    let core_routing = routing.to_core_routing()?;
                    let remote = CodecMask::from_bits(
                        ctx.event_wire_codec_mask(event_name, &core_routing).bits()
                            & CodecMask::ALL.bits(),
                    )
                    .unwrap_or(CodecMask::EMPTY);
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload = encode_portable(codec, value)
                        .map_err(|e| EventError::new(e.to_string()))?;
                    let wire = cordis_core::event::OpaqueWirePayload {
                        codec: cordis_core::event::WireCodecId::from(codec),
                        bytes: cordis_core::event::WireBytes::Shared(Arc::from(payload.as_slice())),
                        origin_tag: Some(origin_tag),
                    };
                    match ctx
                        .waterfall_wire(event_name, core_routing, wire, |w| async move {
                            Ok::<_, std::convert::Infallible>(w)
                        })
                        .await
                    {
                        Ok(out) => {
                            let out_codec = WireCodec::try_from(out.codec)
                                .map_err(|_| EventError::new("invalid waterfall wire codec"))?;
                            let out_bytes = AbiBytes::from_slice(out.bytes.as_slice());
                            return decode_portable(out_codec, &out_bytes)
                                .map_err(|e| EventError::new(e.to_string()));
                        }
                        Err(cordis_core::event::DispatchError::WireCodecUnsupported { .. })
                            if attempt == 0 =>
                        {
                            continue;
                        }
                        Err(e) => {
                            return Err(EventError::from_plugin_error(
                                event_name,
                                PluginError::from(e),
                            ));
                        }
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("null AbiHostContext"));
                }
                let target_scope = routing_to_stabby_target_scope(host, &routing)?;
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                for attempt in 0..2u8 {
                    let remote = (vt.event_codec_mask)(
                        host.host_data(),
                        AbiStr::from(event_name),
                        target_scope.clone(),
                    );
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload = encode_portable(codec, value)
                        .map_err(|e| EventError::new(e.to_string()))?;
                    match (vt.waterfall_event)(
                        host.host_data(),
                        AbiStr::from(event_name),
                        target_scope.clone(),
                        codec,
                        payload,
                        cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(origin_tag),
                    )
                    .await
                    {
                        AbiOutcome::Ok(env) => {
                            return decode_portable(env.codec, &env.payload)
                                .map_err(|e| EventError::new(e.to_string()));
                        }
                        AbiOutcome::Err(e)
                            if e.status == AbiStatusCode::CodecChanged && attempt == 0 =>
                        {
                            continue;
                        }
                        AbiOutcome::Err(e) => {
                            return Err(EventError::from_abi_error(event_name, e));
                        }
                        AbiOutcome::Panicked(diag) => {
                            return Err(EventError::new(format!(
                                "host waterfall_event panicked: {}",
                                diag.as_str()
                            )));
                        }
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let target_scope = routing_to_wasm_target_scope(&routing)?;
                for attempt in 0..2u8 {
                    let remote = resource.ops().event_codec_mask(event_name, target_scope);
                    let codec = select_event_codec(local_codecs, remote).ok_or_else(|| {
                        EventError::CodecUnsupported {
                            event: event_name.to_owned(),
                            detail: "no mutually supported wire codec".to_owned(),
                        }
                    })?;
                    let payload = encode_portable(codec, value)
                        .map_err(|e| EventError::new(e.to_string()))?;
                    match resource.ops().waterfall_event(
                        event_name,
                        target_scope,
                        codec,
                        payload,
                        Some(origin_tag),
                    ) {
                        Ok((resp_codec, resp_bytes)) => {
                            return decode_portable(resp_codec, &resp_bytes)
                                .map_err(|e| EventError::new(e.to_string()));
                        }
                        Err(e)
                            if e.status_code() == AbiStatusCode::CodecChanged && attempt == 0 =>
                        {
                            continue;
                        }
                        Err(e) => return Err(EventError::from_plugin_error(event_name, e)),
                    }
                }
                Err(EventError::CodecChanged {
                    event: event_name.to_owned(),
                })
            }
        }
    }

    /// Subscribes an `Observer` listener for a portable event across Static,
    /// Stabby, and Wasm contexts, decoding each payload into `T`.
    pub fn on_portable<T, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send + 'static + for<'de> Deserialize<'de> + Archive,
        T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<()>> + Send + 'static,
    {
        self.on_portable_with(
            event_name,
            local_codecs,
            crate::event::ListenerOptions::default(),
            handler,
        )
    }

    /// Subscribes an `Observer` listener for a portable event with explicit
    /// [`crate::event::ListenerOptions`] (`global`, `prepend`, `once`).
    pub fn on_portable_with<T, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send + 'static + for<'de> Deserialize<'de> + Archive,
        T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<()>> + Send + 'static,
    {
        if local_codecs.is_empty() {
            return Err(EventError::new(
                "on_portable requires a non-empty CodecMask",
            ));
        }
        let handler = Arc::new(handler);
        self.register_raw_observer(event_name, local_codecs, opts, move |codec, payload| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let val: T = decode_portable(codec, &payload)?;
                handler(val).await
            })
        })
    }

    /// Subscribes a zero-copy `rkyv` `Observer` listener across Static, Stabby,
    /// and Wasm contexts, delivering a validated [`ArchivedView<T>`] directly
    /// without allocating or deserializing `T`.
    pub fn on_archived<T, F, Fut>(
        &self,
        event_name: &str,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Archive + 'static,
        T::Archived: rkyv::Portable
            + Sync
            + for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            >,
        F: Fn(ArchivedView<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<()>> + Send + 'static,
    {
        self.on_archived_with(
            event_name,
            crate::event::ListenerOptions::default(),
            handler,
        )
    }

    /// Subscribes a zero-copy `rkyv` `Observer` listener with explicit
    /// [`crate::event::ListenerOptions`] (`global`, `prepend`, `once`).
    pub fn on_archived_with<T, F, Fut>(
        &self,
        event_name: &str,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Archive + 'static,
        T::Archived: rkyv::Portable
            + Sync
            + for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            >,
        F: Fn(ArchivedView<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<()>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register_raw_observer(
            event_name,
            CodecMask::from_codec(WireCodec::Rkyv),
            opts,
            move |codec, payload| {
                let handler = Arc::clone(&handler);
                Box::pin(async move {
                    let view = decode_archived::<T>(codec, &payload)?;
                    handler(view).await
                })
            },
        )
    }

    /// Subscribes a portable `Responder` listener across Static, Stabby, and
    /// Wasm contexts. Returning `Ok(Some(out))` answers the query; returning
    /// `Ok(None)` delegates to the next responder.
    pub fn on_portable_responder<Args, Out, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        Args: Send + 'static + for<'de> Deserialize<'de> + Archive,
        Args::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            > + rkyv::Deserialize<Args, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
        Out: Send + 'static + Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
        F: Fn(Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<Option<Out>>> + Send + 'static,
    {
        if local_codecs.is_empty() {
            return Err(EventError::new(
                "on_portable_responder requires a non-empty CodecMask",
            ));
        }
        let handler = Arc::new(handler);
        let raw = Arc::new(move |codec: WireCodec, payload: AbiBytes| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let args: Args = decode_portable(codec, &payload)?;
                match handler(args).await? {
                    Some(out) => {
                        let bytes = encode_portable(codec, &out)?;
                        Ok(Some((codec, bytes)))
                    }
                    None => Ok(None),
                }
            }) as BoxFuture<'static, PluginResult<Option<(WireCodec, AbiBytes)>>>
        });
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let reg = ctx
                    .on_wire_with(
                        event_name,
                        cordis_core::event::WireCodecMask::from(local_codecs),
                        cordis_core::event::responder(
                            move |_ctx, payload: cordis_core::event::OpaqueWirePayload| {
                                let raw = Arc::clone(&raw);
                                async move {
                                    let codec =
                                        WireCodec::try_from(payload.codec).map_err(|_| {
                                            PluginError::with_status(
                                                AbiStatusCode::CodecUnsupported,
                                                "invalid incoming wire codec",
                                            )
                                        })?;
                                    let bytes = AbiBytes::from_slice(payload.bytes.as_slice());
                                    match raw(codec, bytes).await? {
                                        Some((out_codec, out_bytes)) => Ok::<
                                            Option<cordis_core::event::OpaqueWirePayload>,
                                            PluginError,
                                        >(
                                            Some(cordis_core::event::OpaqueWirePayload {
                                                codec: cordis_core::event::WireCodecId::from(
                                                    out_codec,
                                                ),
                                                bytes: cordis_core::event::WireBytes::Shared(
                                                    Arc::from(out_bytes.as_slice()),
                                                ),
                                                origin_tag: payload.origin_tag,
                                            }),
                                        ),
                                        None => Ok(None),
                                    }
                                }
                            },
                        ),
                        opts,
                    )
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(EventSubscription {
                    backend: EventSubscriptionBackend::Static(crate::sync_lock::FastMutex::new(
                        Some(reg),
                    )),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => Self::register_stabby_reply_listener(
                host,
                event_name,
                cordis_plugin_abi::c_abi_v1::ROLE_RESPONDER,
                local_codecs,
                opts,
                raw,
            ),
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => Self::register_wasm_reply_listener(
                resource,
                runtime,
                event_name,
                WasmEventRole::Responder,
                local_codecs,
                opts,
                raw,
            ),
        }
    }

    /// Subscribes a portable `Mapper` listener across Static, Stabby, and Wasm
    /// contexts, transforming waterfall values in-flight.
    pub fn on_portable_mapper<T, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send
            + 'static
            + Serialize
            + for<'de> Deserialize<'de>
            + Archive
            + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
        T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<T>> + Send + 'static,
    {
        if local_codecs.is_empty() {
            return Err(EventError::new(
                "on_portable_mapper requires a non-empty CodecMask",
            ));
        }
        let handler = Arc::new(handler);
        let raw = Arc::new(move |codec: WireCodec, payload: AbiBytes| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let val: T = decode_portable(codec, &payload)?;
                let updated = handler(val).await?;
                let bytes = encode_portable(codec, &updated)?;
                Ok(Some((codec, bytes)))
            }) as BoxFuture<'static, PluginResult<Option<(WireCodec, AbiBytes)>>>
        });
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let reg = ctx
                    .on_wire_with(
                        event_name,
                        cordis_core::event::WireCodecMask::from(local_codecs),
                        cordis_core::event::mapper(
                            move |_ctx, payload: cordis_core::event::OpaqueWirePayload| {
                                let raw = Arc::clone(&raw);
                                async move {
                                    let codec = WireCodec::try_from(payload.codec).map_err(|_| {
                                        PluginError::with_status(
                                            AbiStatusCode::CodecUnsupported,
                                            "invalid incoming wire codec",
                                        )
                                    })?;
                                    let bytes = AbiBytes::from_slice(payload.bytes.as_slice());
                                    match raw(codec, bytes).await? {
                                        Some((out_codec, out_bytes)) => {
                                            Ok::<cordis_core::event::OpaqueWirePayload, PluginError>(
                                                cordis_core::event::OpaqueWirePayload {
                                                    codec: cordis_core::event::WireCodecId::from(out_codec),
                                                    bytes: cordis_core::event::WireBytes::Shared(
                                                        Arc::from(out_bytes.as_slice()),
                                                    ),
                                                    origin_tag: payload.origin_tag,
                                                },
                                            )
                                        }
                                        None => Ok(payload),
                                    }
                                }
                            },
                        ),
                        opts,
                    )
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(EventSubscription {
                    backend: EventSubscriptionBackend::Static(crate::sync_lock::FastMutex::new(
                        Some(reg),
                    )),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => Self::register_stabby_reply_listener(
                host,
                event_name,
                cordis_plugin_abi::c_abi_v1::ROLE_MAPPER,
                local_codecs,
                opts,
                raw,
            ),
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => Self::register_wasm_reply_listener(
                resource,
                runtime,
                event_name,
                WasmEventRole::Mapper,
                local_codecs,
                opts,
                raw,
            ),
        }
    }

    /// Subscribes a portable `Around` middleware listener across Static and
    /// Stabby contexts, receiving the decoded value and a [`PortableNext<T>`]
    /// continuation.
    pub fn on_portable_around<T, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send
            + 'static
            + Serialize
            + for<'de> Deserialize<'de>
            + Archive
            + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
        T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
        F: Fn(T, PortableNext<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<T>> + Send + 'static,
    {
        if local_codecs.is_empty() {
            return Err(EventError::new(
                "on_portable_around requires a non-empty CodecMask",
            ));
        }
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let handler = Arc::new(handler);
                let reg = ctx
                    .on_wire_with(
                        event_name,
                        cordis_core::event::WireCodecMask::from(local_codecs),
                        cordis_core::event::around(
                            move |_ctx,
                                  payload: cordis_core::event::OpaqueWirePayload,
                                  next: cordis_core::event::Next<cordis_core::event::WireEvent>| {
                                let handler = Arc::clone(&handler);
                                async move {
                                    let codec = WireCodec::try_from(payload.codec).map_err(|_| {
                                        PluginError::with_status(
                                            AbiStatusCode::CodecUnsupported,
                                            "invalid incoming wire codec",
                                        )
                                    })?;
                                    let origin_tag = payload.origin_tag;
                                    let val: T = decode_portable(
                                        codec,
                                        &AbiBytes::from_slice(payload.bytes.as_slice()),
                                    )?;
                                    let pnext = PortableNext {
                                        invoke: Box::new(move |next_val: T| {
                                            Box::pin(async move {
                                                let encoded = encode_portable(codec, &next_val)?;
                                                let wire = cordis_core::event::OpaqueWirePayload {
                                                    codec: cordis_core::event::WireCodecId::from(codec),
                                                    bytes: cordis_core::event::WireBytes::Shared(
                                                        Arc::from(encoded.as_slice()),
                                                    ),
                                                    origin_tag,
                                                };
                                                let out = next.call(wire).await.map_err(PluginError::from)?;
                                                let out_codec = WireCodec::try_from(out.codec)
                                                    .map_err(|_| {
                                                        PluginError::with_status(
                                                            AbiStatusCode::CodecUnsupported,
                                                            "invalid around continuation wire codec",
                                                        )
                                                    })?;
                                                decode_portable(
                                                    out_codec,
                                                    &AbiBytes::from_slice(out.bytes.as_slice()),
                                                )
                                            })
                                        }),
                                    };
                                    let final_val = handler(val, pnext).await?;
                                    let final_bytes = encode_portable(codec, &final_val)?;
                                    Ok::<cordis_core::event::OpaqueWirePayload, PluginError>(
                                        cordis_core::event::OpaqueWirePayload {
                                            codec: cordis_core::event::WireCodecId::from(codec),
                                            bytes: cordis_core::event::WireBytes::Shared(Arc::from(
                                                final_bytes.as_slice(),
                                            )),
                                            origin_tag,
                                        },
                                    )
                                }
                            },
                        ),
                        opts,
                    )
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(EventSubscription {
                    backend: EventSubscriptionBackend::Static(crate::sync_lock::FastMutex::new(
                        Some(reg),
                    )),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("null AbiHostContext"));
                }
                let handler = Arc::new(handler);
                type AroundFn = Arc<
                    dyn Fn(
                            WireCodec,
                            AbiBytes,
                            cordis_plugin_abi::stabby_v1::AbiAroundNext,
                        ) -> BoxFuture<'static, PluginResult<AbiEnvelope>>
                        + Send
                        + Sync,
                >;
                struct AroundState {
                    handler: AroundFn,
                }
                extern "C" fn trampoline(
                    state: *mut core::ffi::c_void,
                    codec: WireCodec,
                    payload: AbiBytes,
                    next: cordis_plugin_abi::stabby_v1::AbiAroundNext,
                ) -> cordis_plugin_abi::future::AbiFuture<
                    cordis_plugin_abi::stabby_v1::stabby::option::Option<AbiEnvelope>,
                > {
                    if state.is_null() {
                        return cordis_plugin_abi::future::AbiFuture::err(
                            cordis_plugin_abi::v1::AbiError::invalid_arg("null event around state"),
                        );
                    }
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // SAFETY: Non-null `state` was constructed via `AbiOwnedPtr::new(AroundState { .. })`.
                        let st = unsafe { &*(state as *const AroundState) };
                        let fut = (st.handler)(codec, payload, next);
                        cordis_plugin_abi::future::AbiFuture::new(async move {
                            match fut.await {
                                Ok(env) => AbiOutcome::Ok(
                                    cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(env),
                                ),
                                Err(e) => AbiOutcome::Err(e.to_abi_error()),
                            }
                        })
                    })) {
                        Ok(fut) => fut,
                        Err(payload) => cordis_plugin_abi::future::AbiFuture::panicked(
                            cordis_plugin_abi::future::normalize_and_drop_panic(payload),
                        ),
                    }
                }
                let state = AbiOwnedPtr::new(AroundState {
                    handler: Arc::new(move |codec, payload, next| {
                        let handler = Arc::clone(&handler);
                        Box::pin(async move {
                            let val: T = decode_portable(codec, &payload)?;
                            let pnext = PortableNext {
                                invoke: Box::new(move |next_val: T| {
                                    Box::pin(async move {
                                        let encoded = encode_portable(codec, &next_val)?;
                                        match next.call(codec, encoded).await {
                                            AbiOutcome::Ok(env) => {
                                                decode_portable(env.codec, &env.payload)
                                            }
                                            AbiOutcome::Err(e) => Err(PluginError::from(e)),
                                            AbiOutcome::Panicked(diag) => {
                                                Err(PluginError::new(format!(
                                                    "around continuation panicked: {}",
                                                    diag.as_str()
                                                )))
                                            }
                                        }
                                    })
                                }),
                            };
                            let out = handler(val, pnext).await?;
                            let out_bytes = encode_portable(codec, &out)?;
                            Ok(AbiEnvelope::new(codec, out_bytes))
                        })
                    }),
                });
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.register_event_listener)(
                    host.host_data(),
                    AbiStr::from(event_name),
                    cordis_plugin_abi::c_abi_v1::ROLE_AROUND,
                    listener_options_to_abi_flags(opts),
                    local_codecs,
                    state,
                    trampoline,
                ) {
                    AbiOutcome::Ok(reg_id) => Ok(EventSubscription {
                        backend: EventSubscriptionBackend::Stabby {
                            host: host.clone(),
                            reg_id: crate::sync_lock::FastMutex::new(Some(reg_id)),
                        },
                    }),
                    AbiOutcome::Err(e) => Err(EventError::from_abi_error(event_name, e)),
                    AbiOutcome::Panicked(diag) => Err(EventError::new(format!(
                        "host register_event_listener panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { .. } => {
                let _ = (event_name, opts, handler);
                Err(EventError::new(
                    "on_portable_around is not supported on Wasm contexts",
                ))
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn register_stabby_reply_listener(
        host: &AbiHostContext,
        event_name: &str,
        role: u8,
        codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: WireReplyHandler,
    ) -> Result<EventSubscription, EventError> {
        if host.is_null() {
            return Err(EventError::new("null AbiHostContext"));
        }
        struct ReplyState {
            handler: WireReplyHandler,
        }
        extern "C" fn trampoline(
            state: *mut core::ffi::c_void,
            codec: WireCodec,
            payload: AbiBytes,
            _next: cordis_plugin_abi::stabby_v1::AbiAroundNext,
        ) -> cordis_plugin_abi::future::AbiFuture<
            cordis_plugin_abi::stabby_v1::stabby::option::Option<AbiEnvelope>,
        > {
            if state.is_null() {
                return cordis_plugin_abi::future::AbiFuture::err(
                    cordis_plugin_abi::v1::AbiError::invalid_arg("null event listener state"),
                );
            }
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // SAFETY: Non-null `state` was constructed via `AbiOwnedPtr::new(ReplyState { .. })`.
                let st = unsafe { &*(state as *const ReplyState) };
                let fut = (st.handler)(codec, payload);
                cordis_plugin_abi::future::AbiFuture::new(async move {
                    match fut.await {
                        Ok(Some((c, b))) => AbiOutcome::Ok(
                            cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                                AbiEnvelope::new(c, b),
                            ),
                        ),
                        Ok(None) => AbiOutcome::Ok(
                            cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
                        ),
                        Err(e) => AbiOutcome::Err(e.to_abi_error()),
                    }
                })
            })) {
                Ok(fut) => fut,
                Err(payload) => cordis_plugin_abi::future::AbiFuture::panicked(
                    cordis_plugin_abi::future::normalize_and_drop_panic(payload),
                ),
            }
        }
        let state = AbiOwnedPtr::new(ReplyState { handler });
        // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
        let vt = unsafe { &*host.vtable() };
        match (vt.register_event_listener)(
            host.host_data(),
            AbiStr::from(event_name),
            role,
            listener_options_to_abi_flags(opts),
            codecs,
            state,
            trampoline,
        ) {
            AbiOutcome::Ok(reg_id) => Ok(EventSubscription {
                backend: EventSubscriptionBackend::Stabby {
                    host: host.clone(),
                    reg_id: crate::sync_lock::FastMutex::new(Some(reg_id)),
                },
            }),
            AbiOutcome::Err(e) => Err(EventError::from_abi_error(event_name, e)),
            AbiOutcome::Panicked(diag) => Err(EventError::new(format!(
                "host register_event_listener panicked: {}",
                diag.as_str()
            ))),
        }
    }

    fn register_raw_observer<F>(
        &self,
        event_name: &str,
        codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        F: Fn(WireCodec, AbiBytes) -> BoxFuture<'static, PluginResult<()>> + Send + Sync + 'static,
    {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let handler = Arc::new(handler);
                let reg = ctx
                    .on_wire_with(
                        event_name,
                        cordis_core::event::WireCodecMask::from(codecs),
                        cordis_core::event::observer(
                            move |_ctx, payload: cordis_core::event::OpaqueWirePayload| {
                                let handler = Arc::clone(&handler);
                                async move {
                                    let codec =
                                        WireCodec::try_from(payload.codec).map_err(|_| {
                                            PluginError::with_status(
                                                AbiStatusCode::CodecUnsupported,
                                                "invalid incoming wire codec",
                                            )
                                        })?;
                                    let bytes = AbiBytes::from_slice(payload.bytes.as_slice());
                                    handler(codec, bytes).await
                                }
                            },
                        ),
                        opts,
                    )
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(EventSubscription {
                    backend: EventSubscriptionBackend::Static(crate::sync_lock::FastMutex::new(
                        Some(reg),
                    )),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let handler = Arc::new(handler);
                Self::register_stabby_reply_listener(
                    host,
                    event_name,
                    cordis_plugin_abi::c_abi_v1::ROLE_OBSERVER,
                    codecs,
                    opts,
                    Arc::new(move |codec, payload| {
                        let handler = Arc::clone(&handler);
                        Box::pin(async move {
                            handler(codec, payload).await?;
                            Ok(None)
                        })
                    }),
                )
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                let handler = Arc::new(handler);
                Self::register_wasm_reply_listener(
                    resource,
                    runtime,
                    event_name,
                    WasmEventRole::Observer,
                    codecs,
                    opts,
                    Arc::new(move |codec, payload| {
                        let handler = Arc::clone(&handler);
                        Box::pin(async move {
                            handler(codec, payload).await?;
                            Ok(None)
                        })
                    }),
                )
            }
        }
    }

    /// Registers a prefix-matched raw wire event observer (`prefix`, e.g. `"ns/"`)
    /// across Static and Stabby contexts.
    ///
    /// Receives `(matched_event_name, codec, payload, origin_tag)`.
    pub fn on_wire_prefix<F, Fut>(
        &self,
        prefix: &str,
        codecs: CodecMask,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        F: Fn(String, WireCodec, AbiBytes, Option<u64>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<()>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.on_wire_prefix_query(
            prefix,
            codecs,
            crate::event::ListenerOptions::default(),
            move |name, codec, payload, origin| {
                let handler = Arc::clone(&handler);
                async move {
                    handler(name, codec, payload, origin).await?;
                    Ok(None)
                }
            },
        )
    }

    /// Registers a prefix-matched raw wire event listener supporting query/waterfall
    /// responses (`Ok(Some((codec, bytes)))`) and explicit [`crate::event::ListenerOptions`].
    pub fn on_wire_prefix_query<F, Fut>(
        &self,
        prefix: &str,
        codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        F: Fn(String, WireCodec, AbiBytes, Option<u64>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<Option<(WireCodec, AbiBytes)>>> + Send + 'static,
    {
        if codecs.is_empty() {
            return Err(EventError::new(
                "on_wire_prefix_query requires a non-empty CodecMask",
            ));
        }
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let handler = Arc::new(handler);
                let reg = ctx
                    .on_wire_prefix_with(
                        prefix,
                        cordis_core::event::WireCodecMask::from(codecs),
                        move |_ctx, name: &str, payload: cordis_core::event::OpaqueWirePayload| {
                            let handler = Arc::clone(&handler);
                            let name = name.to_owned();
                            let origin = payload.origin_tag;
                            async move {
                                let codec = WireCodec::try_from(payload.codec).map_err(|_| {
                                    PluginError::with_status(
                                        AbiStatusCode::CodecUnsupported,
                                        "invalid incoming wire codec",
                                    )
                                })?;
                                let bytes = AbiBytes::from_slice(payload.bytes.as_slice());
                                match handler(name, codec, bytes, origin).await? {
                                    Some((out_codec, out_bytes)) => Ok::<
                                        Option<cordis_core::event::OpaqueWirePayload>,
                                        PluginError,
                                    >(
                                        Some(cordis_core::event::OpaqueWirePayload {
                                            codec: cordis_core::event::WireCodecId::from(out_codec),
                                            bytes: cordis_core::event::WireBytes::Shared(
                                                Arc::from(out_bytes.as_slice()),
                                            ),
                                            origin_tag: origin,
                                        }),
                                    ),
                                    None => Ok(None),
                                }
                            }
                        },
                        opts,
                    )
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(EventSubscription {
                    backend: EventSubscriptionBackend::Static(crate::sync_lock::FastMutex::new(
                        Some(reg),
                    )),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("null AbiHostContext"));
                }
                type PrefixFn = Arc<
                    dyn Fn(
                            String,
                            WireCodec,
                            AbiBytes,
                            Option<u64>,
                        )
                            -> BoxFuture<'static, PluginResult<Option<(WireCodec, AbiBytes)>>>
                        + Send
                        + Sync,
                >;
                struct PrefixState {
                    handler: PrefixFn,
                }
                extern "C" fn trampoline(
                    state: *mut core::ffi::c_void,
                    event_name: AbiStr,
                    codec: WireCodec,
                    payload: AbiBytes,
                    origin_tag: cordis_plugin_abi::stabby_v1::stabby::option::Option<u64>,
                ) -> cordis_plugin_abi::future::AbiFuture<
                    cordis_plugin_abi::stabby_v1::stabby::option::Option<AbiEnvelope>,
                > {
                    if state.is_null() {
                        return cordis_plugin_abi::future::AbiFuture::err(
                            cordis_plugin_abi::v1::AbiError::invalid_arg(
                                "null prefix listener state",
                            ),
                        );
                    }
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // SAFETY: Non-null `state` was constructed via `AbiOwnedPtr::new(PrefixState { .. })`.
                        let st = unsafe { &*(state as *const PrefixState) };
                        let origin: Option<u64> = origin_tag.into();
                        let fut =
                            (st.handler)(event_name.as_str().to_owned(), codec, payload, origin);
                        cordis_plugin_abi::future::AbiFuture::new(async move {
                            match fut.await {
                                Ok(Some((out_codec, out_bytes))) => AbiOutcome::Ok(
                                    cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                                        AbiEnvelope::new(out_codec, out_bytes),
                                    ),
                                ),
                                Ok(None) => AbiOutcome::Ok(
                                    cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
                                ),
                                Err(e) => AbiOutcome::Err(e.to_abi_error()),
                            }
                        })
                    })) {
                        Ok(fut) => fut,
                        Err(payload) => cordis_plugin_abi::future::AbiFuture::panicked(
                            cordis_plugin_abi::future::normalize_and_drop_panic(payload),
                        ),
                    }
                }
                let state = AbiOwnedPtr::new(PrefixState {
                    handler: Arc::new(move |name, codec, payload, origin| {
                        Box::pin(handler(name, codec, payload, origin))
                    }),
                });
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.on_wire_prefix)(
                    host.host_data(),
                    AbiStr::from(prefix),
                    listener_options_to_abi_flags(opts),
                    codecs,
                    state,
                    trampoline,
                ) {
                    AbiOutcome::Ok(reg_id) => Ok(EventSubscription {
                        backend: EventSubscriptionBackend::Stabby {
                            host: host.clone(),
                            reg_id: crate::sync_lock::FastMutex::new(Some(reg_id)),
                        },
                    }),
                    AbiOutcome::Err(e) => Err(EventError::from_abi_error(prefix, e)),
                    AbiOutcome::Panicked(diag) => Err(EventError::new(format!(
                        "host on_wire_prefix panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                let handler = Arc::new(handler);
                let cb_id = runtime
                    .register_event(Arc::new(move |name, codec, payload, origin| {
                        let handler = Arc::clone(&handler);
                        Box::pin(handler(name, codec, payload, origin))
                    }))
                    .map_err(|e| EventError::from_plugin_error(prefix, e))?;
                match resource.ops().subscribe_event_prefix(
                    prefix,
                    codecs,
                    cb_id,
                    listener_options_to_wasm_flags(opts),
                ) {
                    Ok(reg) => {
                        runtime.attach_event_registration(cb_id, reg);
                        Ok(EventSubscription {
                            backend: EventSubscriptionBackend::Wasm {
                                runtime: Arc::clone(runtime),
                                cb_id: crate::sync_lock::FastMutex::new(Some(cb_id)),
                            },
                        })
                    }
                    Err(e) => {
                        runtime.unregister_event(cb_id);
                        Err(EventError::from_plugin_error(prefix, e))
                    }
                }
            }
        }
    }

    /// Injects a pre-encoded raw wire event frame directly across Static,
    /// Stabby, and Wasm contexts without re-encoding (for remoting bridges).
    pub async fn emit_wire_raw(
        &self,
        event_name: &str,
        routing: Routing,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> Result<(), EventError> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let wire = cordis_core::event::OpaqueWirePayload {
                    codec: cordis_core::event::WireCodecId::from(codec),
                    bytes: cordis_core::event::WireBytes::Shared(Arc::from(payload.as_slice())),
                    origin_tag,
                };
                ctx.emit_wire(event_name, routing.to_core_routing()?, wire)
                    .await
                    .map_err(|e| EventError::from_plugin_error(event_name, PluginError::from(e)))
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("null AbiHostContext"));
                }
                let target_scope = routing_to_stabby_target_scope(host, &routing)?;
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.emit_event)(
                    host.host_data(),
                    AbiStr::from(event_name),
                    target_scope,
                    codec,
                    payload,
                    origin_tag.into(),
                )
                .await
                {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(EventError::from_abi_error(event_name, e)),
                    AbiOutcome::Panicked(diag) => Err(EventError::new(format!(
                        "host emit_event panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let target_scope = routing_to_wasm_target_scope(&routing)?;
                resource
                    .ops()
                    .emit_event(event_name, target_scope, codec, payload, origin_tag)
                    .map_err(|e| EventError::from_plugin_error(event_name, e))
            }
        }
    }

    /// Queries responders with a pre-encoded raw wire event frame directly
    /// across Static, Stabby, and Wasm contexts.
    pub async fn query_wire_raw(
        &self,
        event_name: &str,
        routing: Routing,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> Result<QueryOutcome<(WireCodec, AbiBytes)>, EventError> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let wire = cordis_core::event::OpaqueWirePayload {
                    codec: cordis_core::event::WireCodecId::from(codec),
                    bytes: cordis_core::event::WireBytes::Shared(Arc::from(payload.as_slice())),
                    origin_tag,
                };
                match ctx
                    .query_wire(event_name, routing.to_core_routing()?, wire)
                    .await
                    .map_err(|e| EventError::from_plugin_error(event_name, PluginError::from(e)))?
                {
                    QueryOutcome::Answer(resp) => {
                        let out_codec = WireCodec::try_from(resp.codec)
                            .map_err(|_| EventError::new("invalid response wire codec"))?;
                        Ok(QueryOutcome::Answer((
                            out_codec,
                            AbiBytes::from_slice(resp.bytes.as_slice()),
                        )))
                    }
                    QueryOutcome::Miss => Ok(QueryOutcome::Miss),
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("null AbiHostContext"));
                }
                let target_scope = routing_to_stabby_target_scope(host, &routing)?;
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.query_event)(
                    host.host_data(),
                    AbiStr::from(event_name),
                    target_scope,
                    codec,
                    payload,
                    origin_tag.into(),
                )
                .await
                {
                    AbiOutcome::Ok(opt) => match Option::<AbiEnvelope>::from(opt) {
                        Some(env) => Ok(QueryOutcome::Answer((env.codec, env.payload))),
                        None => Ok(QueryOutcome::Miss),
                    },
                    AbiOutcome::Err(e) => Err(EventError::from_abi_error(event_name, e)),
                    AbiOutcome::Panicked(diag) => Err(EventError::new(format!(
                        "host query_event panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let target_scope = routing_to_wasm_target_scope(&routing)?;
                match resource
                    .ops()
                    .query_event(event_name, target_scope, codec, payload, origin_tag)
                    .map_err(|e| EventError::from_plugin_error(event_name, e))?
                {
                    Some(pair) => Ok(QueryOutcome::Answer(pair)),
                    None => Ok(QueryOutcome::Miss),
                }
            }
        }
    }

    /// Runs a waterfall pipeline with a pre-encoded raw wire event frame
    /// directly across Static, Stabby, and Wasm contexts.
    pub async fn waterfall_wire_raw(
        &self,
        event_name: &str,
        routing: Routing,
        codec: WireCodec,
        payload: AbiBytes,
        origin_tag: Option<u64>,
    ) -> Result<(WireCodec, AbiBytes), EventError> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let wire = cordis_core::event::OpaqueWirePayload {
                    codec: cordis_core::event::WireCodecId::from(codec),
                    bytes: cordis_core::event::WireBytes::Shared(Arc::from(payload.as_slice())),
                    origin_tag,
                };
                let out = ctx
                    .waterfall_wire(
                        event_name,
                        routing.to_core_routing()?,
                        wire,
                        |w| async move { Ok::<_, std::convert::Infallible>(w) },
                    )
                    .await
                    .map_err(|e| EventError::from_plugin_error(event_name, PluginError::from(e)))?;
                let out_codec = WireCodec::try_from(out.codec)
                    .map_err(|_| EventError::new("invalid waterfall wire codec"))?;
                Ok((out_codec, AbiBytes::from_slice(out.bytes.as_slice())))
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("null AbiHostContext"));
                }
                let target_scope = routing_to_stabby_target_scope(host, &routing)?;
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.waterfall_event)(
                    host.host_data(),
                    AbiStr::from(event_name),
                    target_scope,
                    codec,
                    payload,
                    origin_tag.into(),
                )
                .await
                {
                    AbiOutcome::Ok(env) => Ok((env.codec, env.payload)),
                    AbiOutcome::Err(e) => Err(EventError::from_abi_error(event_name, e)),
                    AbiOutcome::Panicked(diag) => Err(EventError::new(format!(
                        "host waterfall_event panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let target_scope = routing_to_wasm_target_scope(&routing)?;
                resource
                    .ops()
                    .waterfall_event(event_name, target_scope, codec, payload, origin_tag)
                    .map_err(|e| EventError::from_plugin_error(event_name, e))
            }
        }
    }

    /// Invokes a dynamically named portable service directly with a raw
    /// `(codec, payload)` frame across Static, Stabby, and Wasm contexts.
    pub async fn call_dynamic_portable(
        &self,
        service_name: &str,
        method: &str,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> Result<(WireCodec, AbiBytes), ServiceError> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| ServiceError::new(e.to_string()))?;
                match bridge
                    .ops()
                    .call_portable(
                        ctx,
                        cordis_plugin_abi::core_bridge::CallPortableRequest {
                            name: service_name,
                            contract_fingerprint: None,
                            codec,
                            method,
                            payload,
                        },
                    )
                    .await
                {
                    AbiOutcome::Ok(env) => Ok((env.codec, env.payload)),
                    AbiOutcome::Err(e) => Err(ServiceError::from_abi_error(service_name, e)),
                    AbiOutcome::Panicked(diag) => Err(ServiceError::new(format!(
                        "portable service panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(ServiceError::new("null AbiHostContext"));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.call_portable_service)(
                    host.host_data(),
                    AbiStr::from(service_name),
                    cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
                    codec,
                    AbiStr::from(method),
                    payload,
                )
                .await
                {
                    AbiOutcome::Ok(env) => Ok((env.codec, env.payload)),
                    AbiOutcome::Err(e) => Err(ServiceError::from_abi_error(service_name, e)),
                    AbiOutcome::Panicked(diag) => Err(ServiceError::new(format!(
                        "host call_portable_service panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => resource
                .ops()
                .call_service(service_name, None, codec, method, payload)
                .map_err(|e| ServiceError::from_plugin_error(service_name, e)),
        }
    }

    /// Queries the advertised [`CodecMask`] of a published portable service.
    #[must_use]
    pub fn portable_service_codec_mask(&self, service_name: &str) -> CodecMask {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => ctx
                .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                .ok()
                .and_then(|bridge| {
                    bridge
                        .ops()
                        .portable_service_codec_mask(ctx, service_name)
                        .ok()
                })
                .unwrap_or(CodecMask::EMPTY),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return CodecMask::EMPTY;
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.portable_service_codec_mask)(host.host_data(), AbiStr::from(service_name))
                {
                    AbiOutcome::Ok(mask) => mask,
                    _ => CodecMask::EMPTY,
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => resource
                .ops()
                .service_codec_mask(service_name)
                .unwrap_or(CodecMask::EMPTY),
        }
    }

    /// Queries the intersection [`CodecMask`] supported by wire listeners
    /// subscribed to `event_name`.
    #[must_use]
    pub fn event_wire_codec_mask(&self, event_name: &str) -> CodecMask {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => CodecMask::from_bits(
                ctx.event_wire_codec_mask(event_name, &cordis_core::event::Routing::Unscoped)
                    .bits()
                    & CodecMask::ALL.bits(),
            )
            .unwrap_or(CodecMask::EMPTY),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return CodecMask::EMPTY;
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                (vt.event_codec_mask)(
                    host.host_data(),
                    AbiStr::from(event_name),
                    cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
                )
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                resource.ops().event_codec_mask(event_name, None)
            }
        }
    }

    /// Publishes a dynamically named portable service handler across Static,
    /// Stabby, and Wasm contexts (e.g., for remoting proxy bridges).
    pub fn provide_dynamic_portable<F, Fut>(
        &self,
        service_name: &str,
        codec_mask: CodecMask,
        handler: F,
    ) -> Result<DynamicServiceHandle, ServiceError>
    where
        F: Fn(String, WireCodec, AbiBytes) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<AbiBytes>> + Send + 'static,
    {
        if codec_mask.is_empty() {
            return Err(ServiceError::new(
                "provide_dynamic_portable requires a non-empty CodecMask",
            ));
        }
        #[cfg(not(target_arch = "wasm32"))]
        type DynPortableFn = Arc<
            dyn Fn(String, WireCodec, AbiBytes) -> BoxFuture<'static, PluginResult<AbiBytes>>
                + Send
                + Sync,
        >;
        #[cfg(not(target_arch = "wasm32"))]
        struct DynPortableState {
            ctx: Context,
            codec_mask: CodecMask,
            handler: DynPortableFn,
        }
        #[cfg(not(target_arch = "wasm32"))]
        extern "C" fn dyn_trampoline(
            state: *mut core::ffi::c_void,
            method: AbiStr,
            codec: WireCodec,
            payload: AbiBytes,
        ) -> cordis_plugin_abi::future::AbiFuture<AbiEnvelope> {
            if state.is_null() {
                return cordis_plugin_abi::future::AbiFuture::err(
                    cordis_plugin_abi::v1::AbiError::invalid_arg("null dynamic service state"),
                );
            }
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // SAFETY: Non-null `state` was constructed via `AbiOwnedPtr::new(DynPortableState { .. })`.
                let st = unsafe { &*(state as *const DynPortableState) };
                if !st.codec_mask.contains(codec) {
                    return cordis_plugin_abi::future::AbiFuture::err(
                        cordis_plugin_abi::v1::AbiError::new(
                            AbiStatusCode::CodecUnsupported,
                            AbiStr::from_str_slice(AbiStatusCode::CodecUnsupported.default_code()),
                            AbiStr::from(format!(
                                "wire codec `{codec:?}` is not allowed by this dynamic service"
                            )),
                        ),
                    );
                }
                let caller = st.ctx.capture_caller_context();
                let handler = Arc::clone(&st.handler);
                let method = method.as_str().to_owned();
                cordis_plugin_abi::future::AbiFuture::new(async move {
                    let res =
                        crate::permissions::with_optional_caller_context(caller, async move {
                            handler(method, codec, payload).await
                        })
                        .await;
                    match res {
                        Ok(bytes) => AbiOutcome::Ok(AbiEnvelope::new(codec, bytes)),
                        Err(e) => AbiOutcome::Err(e.to_abi_error()),
                    }
                })
            })) {
                Ok(fut) => fut,
                Err(payload) => cordis_plugin_abi::future::AbiFuture::panicked(
                    cordis_plugin_abi::future::normalize_and_drop_panic(payload),
                ),
            }
        }

        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| ServiceError::new(e.to_string()))?;
                let state = AbiOwnedPtr::new(DynPortableState {
                    ctx: self.clone(),
                    codec_mask,
                    handler: Arc::new(move |method, codec, payload| {
                        Box::pin(handler(method, codec, payload))
                    }),
                });
                let req = cordis_plugin_abi::core_bridge::ProvideServiceRequest {
                    name: service_name.to_owned(),
                    static_native: None,
                    native_abi: None,
                    portable: Some(cordis_plugin_abi::core_bridge::PortableLaneSpec {
                        contract_fingerprint: None,
                        codec_mask,
                        state,
                        dispatch: dyn_trampoline,
                    }),
                };
                let handle = bridge
                    .ops()
                    .provide_service(ctx, req)
                    .map_err(|e| ServiceError::from_abi_error(service_name, e))?;
                Ok(DynamicServiceHandle {
                    service_name: service_name.to_owned(),
                    backend: DynamicServiceBackend::Static(parking_lot::Mutex::new(Some(handle))),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(ServiceError::new("null AbiHostContext"));
                }
                let state = AbiOwnedPtr::new(DynPortableState {
                    ctx: self.clone(),
                    codec_mask,
                    handler: Arc::new(move |method, codec, payload| {
                        Box::pin(handler(method, codec, payload))
                    }),
                });
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.provide_service)(
                    host.host_data(),
                    AbiProvideServiceRequest {
                        name: AbiStr::from(service_name),
                        native_lane: cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
                        portable_lane: cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                            AbiPortableServiceLane {
                                contract_fingerprint:
                                    cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
                                codec_mask,
                                state,
                                dispatch: dyn_trampoline,
                            },
                        ),
                    },
                ) {
                    AbiOutcome::Ok(pub_id) => Ok(DynamicServiceHandle {
                        service_name: service_name.to_owned(),
                        backend: DynamicServiceBackend::Stabby {
                            host: host.clone(),
                            pub_id: crate::sync_lock::FastMutex::new(Some(pub_id)),
                        },
                    }),
                    AbiOutcome::Err(e) => Err(ServiceError::from_abi_error(service_name, e)),
                    AbiOutcome::Panicked(diag) => Err(ServiceError::new(format!(
                        "host provide_service panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                let handler = Arc::new(handler);
                let ctx_resource = resource.clone();
                let weak_runtime = Arc::downgrade(runtime);
                let container_dirs = self.container_dirs.clone();
                let cb_id = runtime
                    .register_service(Arc::new(move |method, codec, payload| {
                        if !codec_mask.contains(codec) {
                            return Box::pin(async move {
                                Err(PluginError::with_status(
                                    AbiStatusCode::CodecUnsupported,
                                    format!(
                                        "wire codec `{codec:?}` is not allowed by this dynamic service"
                                    ),
                                ))
                            });
                        }
                        let Some(rt) = weak_runtime.upgrade() else {
                            return Box::pin(async {
                                Err(PluginError::with_status(
                                    AbiStatusCode::Draining,
                                    "wasm plugin runtime has been disposed",
                                ))
                            });
                        };
                        let wasm_ctx = Context {
                            backend: ContextBackend::Wasm {
                                resource: ctx_resource.clone(),
                                runtime: rt,
                            },
                            container_dirs: container_dirs.clone(),
                        };
                        let caller = wasm_ctx.capture_caller_context();
                        let handler = Arc::clone(&handler);
                        Box::pin(crate::permissions::with_optional_caller_context(
                            caller,
                            async move { handler(method, codec, payload).await },
                        ))
                    }))
                    .map_err(|e| ServiceError::from_plugin_error(service_name, e))?;
                match resource
                    .ops()
                    .provide_service(service_name, None, codec_mask, cb_id)
                {
                    Ok(reg) => Ok(DynamicServiceHandle {
                        service_name: service_name.to_owned(),
                        backend: DynamicServiceBackend::Wasm {
                            runtime: Arc::clone(runtime),
                            cb_id: crate::sync_lock::FastMutex::new(Some(cb_id)),
                            reg: crate::sync_lock::FastMutex::new(Some(reg)),
                        },
                    }),
                    Err(e) => {
                        runtime.unregister_service(cb_id);
                        Err(ServiceError::from_plugin_error(service_name, e))
                    }
                }
            }
        }
    }

    /// Allocates a fresh isolated service realm.
    pub fn new_service_realm(&self) -> PluginResult<ServiceRealmHandle> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => Ok(ServiceRealmHandle {
                inner: Arc::new(RealmBackend::Static(ctx.new_service_realm())),
            }),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.new_service_realm)(host.host_data()) {
                    AbiOutcome::Ok(handle_id) => Ok(ServiceRealmHandle {
                        inner: Arc::new(RealmBackend::Stabby {
                            host: host.clone(),
                            handle_id,
                        }),
                    }),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host new_service_realm panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let realm = resource.ops().new_service_realm()?;
                Ok(ServiceRealmHandle {
                    inner: Arc::new(RealmBackend::Wasm(realm)),
                })
            }
        }
    }

    /// Derives a child [`Context`] with an isolated service realm for `service_name`.
    pub fn with_isolated_service(&self, service_name: &str) -> PluginResult<Self> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => Ok(Self {
                backend: ContextBackend::Static(ctx.with_isolated_service(service_name)),
                container_dirs: self.container_dirs.clone(),
            }),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                match host.with_isolated_service(AbiStr::from(service_name)) {
                    AbiOutcome::Ok(child) => Ok(Self {
                        backend: ContextBackend::Stabby(child),
                        container_dirs: self.container_dirs.clone(),
                    }),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host with_isolated_service panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                let child = resource.ops().with_isolated_service(service_name)?;
                Ok(Self {
                    backend: ContextBackend::Wasm {
                        resource: child,
                        runtime: Arc::clone(runtime),
                    },
                    container_dirs: self.container_dirs.clone(),
                })
            }
        }
    }

    /// Derives a child [`Context`] bound to explicit `(service_name, realm)` overrides.
    pub fn with_service_realms(
        &self,
        mappings: &[(&str, &ServiceRealmHandle)],
    ) -> PluginResult<Self> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let mut pairs = Vec::with_capacity(mappings.len());
                for (name, handle) in mappings {
                    match handle.inner.as_ref() {
                        RealmBackend::Static(r) => pairs.push((*name, r.clone())),
                        #[cfg(any(
                            all(feature = "host-static", not(target_arch = "wasm32")),
                            target_arch = "wasm32",
                            feature = "wasm-guest-sim"
                        ))]
                        _ => {
                            return Err(PluginError::with_status(
                                AbiStatusCode::InvalidArg,
                                "ServiceRealmHandle backend mismatch",
                            ));
                        }
                    }
                }
                Ok(Self {
                    backend: ContextBackend::Static(
                        ctx.with_service_realms(pairs)
                            .map_err(|e| PluginError::new(e.to_string()))?,
                    ),
                    container_dirs: self.container_dirs.clone(),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                let mut vec = cordis_plugin_abi::stabby_v1::stabby::vec::Vec::new();
                for (name, handle) in mappings {
                    match handle.inner.as_ref() {
                        RealmBackend::Stabby { handle_id, .. } => {
                            vec.push(AbiRealmMapping {
                                service_name: AbiStr::from(*name),
                                realm_handle: *handle_id,
                            });
                        }
                        #[cfg(any(
                            all(feature = "host-static", not(target_arch = "wasm32")),
                            target_arch = "wasm32",
                            feature = "wasm-guest-sim"
                        ))]
                        _ => {
                            return Err(PluginError::with_status(
                                AbiStatusCode::InvalidArg,
                                "ServiceRealmHandle backend mismatch",
                            ));
                        }
                    }
                }
                match host.with_service_realms(vec) {
                    AbiOutcome::Ok(child) => Ok(Self {
                        backend: ContextBackend::Stabby(child),
                        container_dirs: self.container_dirs.clone(),
                    }),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host with_service_realms panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                let mut pairs = Vec::with_capacity(mappings.len());
                for (name, handle) in mappings {
                    match handle.inner.as_ref() {
                        #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
                        RealmBackend::Wasm(r) => pairs.push((*name, r)),
                        #[cfg(not(target_arch = "wasm32"))]
                        #[cfg(any(
                            all(feature = "host-static", not(target_arch = "wasm32")),
                            target_arch = "wasm32",
                            feature = "wasm-guest-sim"
                        ))]
                        _ => {
                            return Err(PluginError::with_status(
                                AbiStatusCode::InvalidArg,
                                "ServiceRealmHandle backend mismatch",
                            ));
                        }
                    }
                }
                let child = resource.ops().with_service_realms(&pairs)?;
                Ok(Self {
                    backend: ContextBackend::Wasm {
                        resource: child,
                        runtime: Arc::clone(runtime),
                    },
                    container_dirs: self.container_dirs.clone(),
                })
            }
        }
    }

    /// Returns this context's current event scope handle.
    pub fn scope(&self) -> PluginResult<ScopeHandle> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => Ok(ScopeHandle {
                inner: Arc::new(ScopeBackend::Static(ctx.scope())),
            }),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.scope)(host.host_data()) {
                    AbiOutcome::Ok(handle_id) => Ok(ScopeHandle {
                        inner: Arc::new(ScopeBackend::Stabby {
                            host: host.clone(),
                            handle_id,
                        }),
                    }),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host scope panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let sc = resource.ops().scope()?;
                Ok(ScopeHandle {
                    inner: Arc::new(ScopeBackend::Wasm(sc)),
                })
            }
        }
    }

    /// Derives a child [`Context`] with a fresh descendant event scope.
    pub fn with_child_scope(&self) -> PluginResult<Self> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => Ok(Self {
                backend: ContextBackend::Static(ctx.with_child_scope()),
                container_dirs: self.container_dirs.clone(),
            }),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => match host.with_child_scope() {
                AbiOutcome::Ok(child) => Ok(Self {
                    backend: ContextBackend::Stabby(child),
                    container_dirs: self.container_dirs.clone(),
                }),
                AbiOutcome::Err(e) => Err(PluginError::from(e)),
                AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                    "host with_child_scope panicked: {}",
                    diag.as_str()
                ))),
            },
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => {
                let child = resource.ops().with_child_scope()?;
                Ok(Self {
                    backend: ContextBackend::Wasm {
                        resource: child,
                        runtime: Arc::clone(runtime),
                    },
                    container_dirs: self.container_dirs.clone(),
                })
            }
        }
    }

    // -----------------------------------------------------------------------
    // Credit-Flow-Controlled Streams (`NonZeroU32` credit, `AP-71`)
    // -----------------------------------------------------------------------

    /// Opens a generation-bound, credit-flow-controlled stream pair.
    pub fn open_stream<T: Send + 'static>(
        &self,
        initial_credit: NonZeroU32,
    ) -> PluginResult<(CordisStreamTx<T>, CordisStreamRx<T>)> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(_) => {
                let queue = NativeBoundedQueue::new(initial_credit);
                let anchor = NativeBoundedQueue::anchor_to_context(&queue, self)?;
                let tx = CordisStreamTx::from_native(Arc::clone(&queue), Some(anchor));
                let rx = CordisStreamRx::from_native(queue);
                Ok((tx, rx))
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_open)(host.host_data(), initial_credit.get()) {
                    AbiOutcome::Ok(pair) => {
                        let codec = WireCodec::Rkyv;
                        let tx = CordisStreamTx::from_stabby(host.clone(), pair.tx_handle, codec);
                        let rx = CordisStreamRx::from_stabby(host.clone(), pair.rx_handle, codec);
                        Ok((tx, rx))
                    }
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_open panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                let (tx_res, rx_res) = resource.ops().stream_open(initial_credit.get())?;
                let tx = CordisStreamTx::from_wasm(tx_res, WireCodec::Rkyv);
                let rx = CordisStreamRx::from_wasm_with_host(resource.clone(), rx_res);
                Ok((tx, rx))
            }
        }
    }

    // -----------------------------------------------------------------------
    // Caller Attribution, Permissions, Container Directories & Logging
    // -----------------------------------------------------------------------

    pub(crate) fn caller_plugin_id_backend_only(&self) -> Option<String> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(_) => None,
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return None;
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.caller_plugin_id)(host.host_data()) {
                    AbiOutcome::Ok(opt) => {
                        Option::<AbiStr>::from(opt).map(|s| s.as_str().to_owned())
                    }
                    _ => None,
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => resource.ops().caller_plugin_id(),
        }
    }

    /// Returns the active caller plugin ID if executing inside a caller-attributed call.
    #[must_use]
    pub fn caller_plugin_id(&self) -> Option<String> {
        if let Some(id) = current_caller_plugin_id() {
            return Some(id);
        }
        self.caller_plugin_id_backend_only()
    }

    pub(crate) fn caller_has_permission_backend_only(&self, permission_id: &str) -> bool {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(_) => false,
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return false;
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                (vt.caller_has_permission)(host.host_data(), AbiStr::from(permission_id))
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                resource.ops().caller_has_permission(permission_id)
            }
        }
    }

    pub(crate) fn capture_caller_context(&self) -> Option<crate::permissions::CallerContext> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(_) => crate::permissions::current_caller_context(),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(_) => {
                self.caller_plugin_id_backend_only()
                    .map(|id| crate::permissions::CallerContext {
                        plugin_id: id,
                        checker: Arc::new(ContextCallerPermissionCheck(self.clone())),
                    })
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { .. } => {
                self.caller_plugin_id_backend_only()
                    .map(|id| crate::permissions::CallerContext {
                        plugin_id: id,
                        checker: Arc::new(ContextCallerPermissionCheck(self.clone())),
                    })
            }
        }
    }

    /// Returns `true` if the active caller holds `permission_id` (fail-closed).
    #[must_use]
    pub fn caller_has_permission(&self, permission_id: &str) -> bool {
        if let Some(allowed) = try_current_caller_has_permission(permission_id) {
            return allowed;
        }
        self.caller_has_permission_backend_only(permission_id)
    }

    /// Returns the plugin's scoped container directory for `kind`.
    pub fn container_dir(&self, kind: ContainerDirKind) -> PluginResult<PathBuf> {
        if let Some(dirs) = current_container_dirs() {
            return Ok(match kind {
                ContainerDirKind::Data => dirs.data_dir,
                ContainerDirKind::Cache => dirs.cache_dir,
                ContainerDirKind::Tmp => dirs.tmp_dir,
            });
        }
        if let Some(dirs) = &self.container_dirs {
            return Ok(match kind {
                ContainerDirKind::Data => dirs.data_dir.clone(),
                ContainerDirKind::Cache => dirs.cache_dir.clone(),
                ContainerDirKind::Tmp => dirs.tmp_dir.clone(),
            });
        }
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(_) => Err(PluginError::with_status(
                AbiStatusCode::PermissionDenied,
                "no container directories bound in current static context",
            )),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.container_dir)(host.host_data(), AbiContainerDirKind::from(kind)) {
                    AbiOutcome::Ok(path) => Ok(PathBuf::from(path.as_str())),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host container_dir panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                resource.ops().container_dir(kind).map(PathBuf::from)
            }
        }
    }

    /// Returns the plugin's persistent data directory.
    pub fn data_dir(&self) -> PluginResult<PathBuf> {
        self.container_dir(ContainerDirKind::Data)
    }

    /// Returns the plugin's cache directory.
    pub fn cache_dir(&self) -> PluginResult<PathBuf> {
        self.container_dir(ContainerDirKind::Cache)
    }

    /// Returns the plugin's temporary scratch directory.
    pub fn tmp_dir(&self) -> PluginResult<PathBuf> {
        self.container_dir(ContainerDirKind::Tmp)
    }

    /// Emits a structured log message routed through the host runtime.
    pub fn log(&self, level: LogLevel, target: &str, message: &str) {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let logger = if target.is_empty() {
                    ctx.logger()
                } else {
                    ctx.logger().with_name(target)
                };
                match level {
                    LogLevel::Error => logger.error(message),
                    LogLevel::Warn => logger.warn(message),
                    LogLevel::Info => logger.info(message),
                    LogLevel::Debug | LogLevel::Trace => logger.debug(message),
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if !host.is_null() {
                    // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                    let vt = unsafe { &*host.vtable() };
                    (vt.log)(
                        host.host_data(),
                        level,
                        AbiStr::from(target),
                        AbiStr::from(message),
                    );
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, .. } => {
                resource.ops().log(level, target, message);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Pure-serde events & waterfalls (no rkyv bounds)
    // -----------------------------------------------------------------------

    /// Negotiates a codec from `mask_serde_codecs(local_codecs)` and emits a
    /// pre-encoded wire event frame with a single retry on `CodecChanged`.
    async fn emit_wire_negotiated(
        &self,
        event_name: &str,
        routing: Routing,
        local_codecs: CodecMask,
        encode: impl Fn(WireCodec) -> Result<AbiBytes, EventError>,
    ) -> Result<(), EventError> {
        let allowed = mask_serde_codecs(local_codecs);
        let origin_tag = ORIGIN_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
        for attempt in 0..2u8 {
            let remote = self.event_wire_codec_mask(event_name);
            let codec = select_event_codec(allowed, remote).ok_or_else(|| {
                EventError::CodecUnsupported {
                    event: event_name.to_owned(),
                    detail: "no mutually supported serde wire codec".to_owned(),
                }
            })?;
            let payload = encode(codec)?;
            match self
                .emit_wire_raw(
                    event_name,
                    routing.clone(),
                    codec,
                    payload,
                    Some(origin_tag),
                )
                .await
            {
                Ok(()) => return Ok(()),
                Err(EventError::CodecChanged { .. }) if attempt == 0 => continue,
                Err(e) => return Err(e),
            }
        }
        Err(EventError::CodecUnsupported {
            event: event_name.to_owned(),
            detail: "serde wire codec changed during retry".to_owned(),
        })
    }

    async fn query_wire_negotiated(
        &self,
        event_name: &str,
        routing: Routing,
        local_codecs: CodecMask,
        encode: impl Fn(WireCodec) -> Result<AbiBytes, EventError>,
    ) -> Result<QueryOutcome<(WireCodec, AbiBytes)>, EventError> {
        let allowed = mask_serde_codecs(local_codecs);
        let origin_tag = ORIGIN_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
        for attempt in 0..2u8 {
            let remote = self.event_wire_codec_mask(event_name);
            let codec = select_event_codec(allowed, remote).ok_or_else(|| {
                EventError::CodecUnsupported {
                    event: event_name.to_owned(),
                    detail: "no mutually supported serde wire codec".to_owned(),
                }
            })?;
            let payload = encode(codec)?;
            match self
                .query_wire_raw(
                    event_name,
                    routing.clone(),
                    codec,
                    payload,
                    Some(origin_tag),
                )
                .await
            {
                Ok(outcome) => return Ok(outcome),
                Err(EventError::CodecChanged { .. }) if attempt == 0 => continue,
                Err(e) => return Err(e),
            }
        }
        Err(EventError::CodecUnsupported {
            event: event_name.to_owned(),
            detail: "serde wire codec changed during retry".to_owned(),
        })
    }

    async fn waterfall_wire_negotiated(
        &self,
        event_name: &str,
        routing: Routing,
        local_codecs: CodecMask,
        encode: impl Fn(WireCodec) -> Result<AbiBytes, EventError>,
    ) -> Result<(WireCodec, AbiBytes), EventError> {
        let allowed = mask_serde_codecs(local_codecs);
        let origin_tag = ORIGIN_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
        for attempt in 0..2u8 {
            let remote = self.event_wire_codec_mask(event_name);
            let codec = select_event_codec(allowed, remote).ok_or_else(|| {
                EventError::CodecUnsupported {
                    event: event_name.to_owned(),
                    detail: "no mutually supported serde wire codec".to_owned(),
                }
            })?;
            let payload = encode(codec)?;
            match self
                .waterfall_wire_raw(
                    event_name,
                    routing.clone(),
                    codec,
                    payload,
                    Some(origin_tag),
                )
                .await
            {
                Ok(out) => return Ok(out),
                Err(EventError::CodecChanged { .. }) if attempt == 0 => continue,
                Err(e) => return Err(e),
            }
        }
        Err(EventError::CodecUnsupported {
            event: event_name.to_owned(),
            detail: "serde wire codec changed during retry".to_owned(),
        })
    }

    /// Emits a pure-`serde` portable event with `local_codecs` masked to
    /// `Json | Cbor | Postcard`.
    pub async fn emit_serde<T>(
        &self,
        event_name: &str,
        routing: Routing,
        args: &T,
        local_codecs: CodecMask,
    ) -> Result<(), EventError>
    where
        T: Serialize,
    {
        self.emit_wire_negotiated(event_name, routing, local_codecs, |codec| {
            encode_serde_portable(codec, args).map_err(|e| EventError::new(e.to_string()))
        })
        .await
    }

    /// Queries a pure-`serde` portable event with `local_codecs` masked to
    /// `Json | Cbor | Postcard`.
    pub async fn query_serde<Args, Out>(
        &self,
        event_name: &str,
        routing: Routing,
        args: &Args,
        local_codecs: CodecMask,
    ) -> Result<QueryOutcome<Out>, EventError>
    where
        Args: Serialize,
        Out: for<'de> Deserialize<'de>,
    {
        match self
            .query_wire_negotiated(event_name, routing, local_codecs, |codec| {
                encode_serde_portable(codec, args).map_err(|e| EventError::new(e.to_string()))
            })
            .await?
        {
            QueryOutcome::Answer((resp_codec, resp_bytes)) => {
                let out: Out = decode_serde_portable(resp_codec, &resp_bytes)
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(QueryOutcome::Answer(out))
            }
            QueryOutcome::Miss => Ok(QueryOutcome::Miss),
        }
    }

    /// Runs a pure-`serde` waterfall event with `local_codecs` masked to
    /// `Json | Cbor | Postcard`.
    pub async fn waterfall_serde<T>(
        &self,
        event_name: &str,
        routing: Routing,
        value: &T,
        local_codecs: CodecMask,
    ) -> Result<T, EventError>
    where
        T: Serialize + for<'de> Deserialize<'de>,
    {
        let (resp_codec, resp_bytes) = self
            .waterfall_wire_negotiated(event_name, routing, local_codecs, |codec| {
                encode_serde_portable(codec, value).map_err(|e| EventError::new(e.to_string()))
            })
            .await?;
        decode_serde_portable(resp_codec, &resp_bytes).map_err(|e| EventError::new(e.to_string()))
    }

    /// Subscribes an `Observer` listener for a pure-`serde` portable event.
    pub fn on_serde<T, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send + 'static + for<'de> Deserialize<'de>,
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<()>> + Send + 'static,
    {
        self.on_serde_with(
            event_name,
            local_codecs,
            crate::event::ListenerOptions::default(),
            handler,
        )
    }

    /// Subscribes an `Observer` listener for a pure-`serde` portable event with
    /// explicit [`crate::event::ListenerOptions`].
    pub fn on_serde_with<T, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send + 'static + for<'de> Deserialize<'de>,
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<()>> + Send + 'static,
    {
        let masked = mask_serde_codecs(local_codecs);
        if masked.is_empty() {
            return Err(EventError::new(
                "on_serde_with requires a non-empty serde CodecMask",
            ));
        }
        let handler = Arc::new(handler);
        self.register_raw_observer(event_name, masked, opts, move |codec, payload| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let val: T = decode_serde_portable(codec, &payload)?;
                handler(val).await
            })
        })
    }

    /// Subscribes a pure-`serde` `Responder` listener for query events.
    pub fn on_serde_responder<Args, Out, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        Args: Send + 'static + for<'de> Deserialize<'de>,
        Out: Send + 'static + Serialize,
        F: Fn(Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<Option<Out>>> + Send + 'static,
    {
        let masked = mask_serde_codecs(local_codecs);
        if masked.is_empty() {
            return Err(EventError::new(
                "on_serde_responder requires a non-empty serde CodecMask",
            ));
        }
        let handler = Arc::new(handler);
        let raw: WireReplyHandler = Arc::new(move |codec: WireCodec, payload: AbiBytes| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let args: Args = decode_serde_portable(codec, &payload)?;
                match handler(args).await? {
                    Some(out) => {
                        let bytes = encode_serde_portable(codec, &out)?;
                        Ok(Some((codec, bytes)))
                    }
                    None => Ok(None),
                }
            })
        });
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let reg = ctx
                    .on_wire_with(
                        event_name,
                        cordis_core::event::WireCodecMask::from(masked),
                        cordis_core::event::responder(
                            move |_ctx, payload: cordis_core::event::OpaqueWirePayload| {
                                let raw = Arc::clone(&raw);
                                async move {
                                    let codec =
                                        WireCodec::try_from(payload.codec).map_err(|_| {
                                            PluginError::with_status(
                                                AbiStatusCode::InvalidArg,
                                                "invalid wire codec",
                                            )
                                        })?;
                                    let bytes = AbiBytes::from_slice(payload.bytes.as_slice());
                                    match raw(codec, bytes).await? {
                                        Some((out_codec, out_bytes)) => Ok::<_, PluginError>(Some(
                                            cordis_core::event::OpaqueWirePayload {
                                                codec: cordis_core::event::WireCodecId::from(
                                                    out_codec,
                                                ),
                                                bytes: cordis_core::event::WireBytes::Shared(
                                                    Arc::from(out_bytes.as_slice()),
                                                ),
                                                origin_tag: payload.origin_tag,
                                            },
                                        )),
                                        None => Ok(None),
                                    }
                                }
                            },
                        ),
                        opts,
                    )
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(EventSubscription {
                    backend: EventSubscriptionBackend::Static(crate::sync_lock::FastMutex::new(
                        Some(reg),
                    )),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => Self::register_stabby_reply_listener(
                host,
                event_name,
                cordis_plugin_abi::c_abi_v1::ROLE_RESPONDER,
                masked,
                opts,
                raw,
            ),
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => Self::register_wasm_reply_listener(
                resource,
                runtime,
                event_name,
                WasmEventRole::Responder,
                masked,
                opts,
                raw,
            ),
        }
    }

    /// Subscribes a pure-`serde` `Mapper` listener for waterfall events.
    pub fn on_serde_mapper<T, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send + 'static + Serialize + for<'de> Deserialize<'de>,
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<T>> + Send + 'static,
    {
        let masked = mask_serde_codecs(local_codecs);
        if masked.is_empty() {
            return Err(EventError::new(
                "on_serde_mapper requires a non-empty serde CodecMask",
            ));
        }
        let handler = Arc::new(handler);
        let raw: WireReplyHandler = Arc::new(move |codec: WireCodec, payload: AbiBytes| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let value: T = decode_serde_portable(codec, &payload)?;
                let next = handler(value).await?;
                let bytes = encode_serde_portable(codec, &next)?;
                Ok(Some((codec, bytes)))
            })
        });
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let reg = ctx
                    .on_wire_with(
                        event_name,
                        cordis_core::event::WireCodecMask::from(masked),
                        cordis_core::event::mapper(
                            move |_ctx, payload: cordis_core::event::OpaqueWirePayload| {
                                let raw = Arc::clone(&raw);
                                async move {
                                    let codec =
                                        WireCodec::try_from(payload.codec).map_err(|_| {
                                            PluginError::with_status(
                                                AbiStatusCode::InvalidArg,
                                                "invalid wire codec",
                                            )
                                        })?;
                                    let bytes = AbiBytes::from_slice(payload.bytes.as_slice());
                                    match raw(codec, bytes).await? {
                                        Some((out_codec, out_bytes)) => Ok::<_, PluginError>(
                                            cordis_core::event::OpaqueWirePayload {
                                                codec: cordis_core::event::WireCodecId::from(
                                                    out_codec,
                                                ),
                                                bytes: cordis_core::event::WireBytes::Shared(
                                                    Arc::from(out_bytes.as_slice()),
                                                ),
                                                origin_tag: payload.origin_tag,
                                            },
                                        ),
                                        None => Ok(payload),
                                    }
                                }
                            },
                        ),
                        opts,
                    )
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(EventSubscription {
                    backend: EventSubscriptionBackend::Static(crate::sync_lock::FastMutex::new(
                        Some(reg),
                    )),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => Self::register_stabby_reply_listener(
                host,
                event_name,
                cordis_plugin_abi::c_abi_v1::ROLE_MAPPER,
                masked,
                opts,
                raw,
            ),
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { resource, runtime } => Self::register_wasm_reply_listener(
                resource,
                runtime,
                event_name,
                WasmEventRole::Mapper,
                masked,
                opts,
                raw,
            ),
        }
    }

    /// Subscribes a pure-`serde` `Around` middleware listener for waterfall events.
    pub fn on_serde_around<T, F, Fut>(
        &self,
        event_name: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send + 'static + Serialize + for<'de> Deserialize<'de>,
        F: Fn(T, PortableNext<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<T>> + Send + 'static,
    {
        let masked = mask_serde_codecs(local_codecs);
        if masked.is_empty() {
            return Err(EventError::new(
                "on_serde_around requires a non-empty serde CodecMask",
            ));
        }
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Static(ctx) => {
                let handler = Arc::new(handler);
                let reg = ctx
                    .on_wire_with(
                        event_name,
                        cordis_core::event::WireCodecMask::from(masked),
                        cordis_core::event::around(
                            move |_ctx,
                                  payload: cordis_core::event::OpaqueWirePayload,
                                  next: cordis_core::event::Next<cordis_core::event::WireEvent>| {
                                let handler = Arc::clone(&handler);
                                async move {
                                let codec = WireCodec::try_from(payload.codec).map_err(|_| {
                                    PluginError::with_status(
                                        AbiStatusCode::CodecUnsupported,
                                        "invalid around wire codec",
                                    )
                                })?;
                                let origin_tag = payload.origin_tag;
                                let val: T = decode_serde_portable(
                                    codec,
                                    &AbiBytes::from_slice(payload.bytes.as_slice()),
                                )?;
                                let pnext = PortableNext {
                                    invoke: Box::new(move |next_val: T| {
                                        Box::pin(async move {
                                            let encoded = encode_serde_portable(codec, &next_val)?;
                                            let wire = cordis_core::event::OpaqueWirePayload {
                                                codec: cordis_core::event::WireCodecId::from(codec),
                                                bytes: cordis_core::event::WireBytes::Shared(
                                                    Arc::from(encoded.as_slice()),
                                                ),
                                                origin_tag,
                                            };
                                            let out =
                                                next.call(wire).await.map_err(PluginError::from)?;
                                            let out_codec =
                                                WireCodec::try_from(out.codec).map_err(|_| {
                                                    PluginError::with_status(
                                                        AbiStatusCode::CodecUnsupported,
                                                        "invalid around continuation wire codec",
                                                    )
                                                })?;
                                            decode_serde_portable(
                                                out_codec,
                                                &AbiBytes::from_slice(out.bytes.as_slice()),
                                            )
                                        })
                                    }),
                                };
                                let final_val = handler(val, pnext).await?;
                                let final_bytes = encode_serde_portable(codec, &final_val)?;
                                Ok::<cordis_core::event::OpaqueWirePayload, PluginError>(
                                    cordis_core::event::OpaqueWirePayload {
                                        codec: cordis_core::event::WireCodecId::from(codec),
                                        bytes: cordis_core::event::WireBytes::Shared(Arc::from(
                                            final_bytes.as_slice(),
                                        )),
                                        origin_tag,
                                    },
                                )
                                }
                            },
                        ),
                        opts,
                    )
                    .map_err(|e| EventError::new(e.to_string()))?;
                Ok(EventSubscription {
                    backend: EventSubscriptionBackend::Static(crate::sync_lock::FastMutex::new(
                        Some(reg),
                    )),
                })
            }
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if host.is_null() {
                    return Err(EventError::new("stabby host context is null"));
                }
                let handler = Arc::new(handler);
                type AroundFn = Arc<
                    dyn Fn(
                            WireCodec,
                            AbiBytes,
                            cordis_plugin_abi::stabby_v1::AbiAroundNext,
                        ) -> BoxFuture<'static, PluginResult<AbiEnvelope>>
                        + Send
                        + Sync,
                >;
                struct AroundState {
                    handler: AroundFn,
                }
                extern "C" fn trampoline(
                    state: *mut core::ffi::c_void,
                    codec: WireCodec,
                    payload: AbiBytes,
                    next: cordis_plugin_abi::stabby_v1::AbiAroundNext,
                ) -> cordis_plugin_abi::future::AbiFuture<
                    cordis_plugin_abi::stabby_v1::stabby::option::Option<AbiEnvelope>,
                > {
                    if state.is_null() {
                        return cordis_plugin_abi::future::AbiFuture::ready(AbiOutcome::Err(
                            cordis_plugin_abi::v1::AbiError::new(
                                AbiStatusCode::InvalidArg,
                                "cordis/invalid-arg",
                                "null around listener state",
                            ),
                        ));
                    }
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // SAFETY: Non-null `state` was constructed via `AbiOwnedPtr::new(AroundState { .. })`.
                        let st = unsafe { &*(state as *const AroundState) };
                        let fut = (st.handler)(codec, payload, next);
                        cordis_plugin_abi::future::AbiFuture::new(async move {
                            match fut.await {
                                Ok(env) => AbiOutcome::Ok(
                                    cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(env),
                                ),
                                Err(e) => AbiOutcome::Err(e.to_abi_error()),
                            }
                        })
                    })) {
                        Ok(fut) => fut,
                        Err(payload) => cordis_plugin_abi::future::AbiFuture::panicked(
                            cordis_plugin_abi::future::normalize_and_drop_panic(payload),
                        ),
                    }
                }
                let state = AbiOwnedPtr::new(AroundState {
                    handler: Arc::new(move |codec, payload, next| {
                        let handler = Arc::clone(&handler);
                        Box::pin(async move {
                            let val: T = decode_serde_portable(codec, &payload)?;
                            let pnext = PortableNext {
                                invoke: Box::new(move |next_val: T| {
                                    Box::pin(async move {
                                        let encoded = encode_serde_portable(codec, &next_val)?;
                                        match next.call(codec, encoded).await {
                                            AbiOutcome::Ok(env) => {
                                                decode_serde_portable(env.codec, &env.payload)
                                            }
                                            AbiOutcome::Err(e) => Err(PluginError::from(e)),
                                            AbiOutcome::Panicked(diag) => {
                                                Err(PluginError::new(format!(
                                                    "around continuation panicked: {}",
                                                    diag.as_str()
                                                )))
                                            }
                                        }
                                    })
                                }),
                            };
                            let out = handler(val, pnext).await?;
                            let out_bytes = encode_serde_portable(codec, &out)?;
                            Ok(AbiEnvelope::new(codec, out_bytes))
                        })
                    }),
                });
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.register_event_listener)(
                    host.host_data(),
                    AbiStr::from(event_name),
                    cordis_plugin_abi::c_abi_v1::ROLE_AROUND,
                    listener_options_to_abi_flags(opts),
                    masked,
                    state,
                    trampoline,
                ) {
                    AbiOutcome::Ok(reg_id) => Ok(EventSubscription {
                        backend: EventSubscriptionBackend::Stabby {
                            host: host.clone(),
                            reg_id: crate::sync_lock::FastMutex::new(Some(reg_id)),
                        },
                    }),
                    AbiOutcome::Err(err) => Err(EventError::from_abi_error(event_name, err)),
                    AbiOutcome::Panicked(diag) => Err(EventError::new(format!(
                        "host register_event_listener panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            ContextBackend::Wasm { .. } => {
                let _ = (opts, handler);
                Err(EventError::CodecUnsupported {
                    event: event_name.to_owned(),
                    detail: "around middleware is not supported for Wasm guests".to_owned(),
                })
            }
        }
    }

    /// Registers a prefix-matched pure-`serde` observer listener with codecs
    /// masked to `Json | Cbor | Postcard`.
    pub fn on_serde_prefix<T, F, Fut>(
        &self,
        prefix: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        T: Send + 'static + serde::de::DeserializeOwned,
        F: Fn(String, T) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<()>> + Send + 'static,
    {
        let masked = mask_serde_codecs(local_codecs);
        if masked.is_empty() {
            return Err(EventError::new(
                "on_serde_prefix requires a non-empty serde CodecMask",
            ));
        }
        let handler = Arc::new(handler);
        self.on_wire_prefix_query(prefix, masked, opts, move |name, codec, bytes, _origin| {
            let handler = Arc::clone(&handler);
            async move {
                let decoded =
                    crate::portable_codec::decode_serde_portable::<T>(codec, bytes.as_slice())?;
                handler(name, decoded).await?;
                Ok(None)
            }
        })
    }

    /// Registers a prefix-matched pure-`serde` query responder listener with
    /// codecs masked to `Json | Cbor | Postcard`.
    pub fn on_serde_prefix_query<Args, Out, F, Fut>(
        &self,
        prefix: &str,
        local_codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: F,
    ) -> Result<EventSubscription, EventError>
    where
        Args: Send + 'static + serde::de::DeserializeOwned,
        Out: Send + 'static + serde::Serialize,
        F: Fn(String, Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<Option<Out>>> + Send + 'static,
    {
        let masked = mask_serde_codecs(local_codecs);
        if masked.is_empty() {
            return Err(EventError::new(
                "on_serde_prefix_query requires a non-empty serde CodecMask",
            ));
        }
        let handler = Arc::new(handler);
        self.on_wire_prefix_query(prefix, masked, opts, move |name, codec, bytes, _origin| {
            let handler = Arc::clone(&handler);
            async move {
                let decoded =
                    crate::portable_codec::decode_serde_portable::<Args>(codec, bytes.as_slice())?;
                match handler(name, decoded).await? {
                    Some(out) => {
                        let encoded = crate::portable_codec::encode_serde_portable(codec, &out)?;
                        Ok(Some((codec, encoded)))
                    }
                    None => Ok(None),
                }
            }
        })
    }
}
