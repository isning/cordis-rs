//! Wasm Component runtime (`WasmHostOps`) context methods and adapters.

use std::sync::Arc;

use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::{AbiStatusCode, CodecMask, ContractFingerprint, WireCodec};

use crate::BoxFuture;
use crate::error::{EventError, PluginError, PluginResult, ServiceError};
use crate::event::{Routing, select_event_codec};
use crate::portable_codec::PortableTransport;
use crate::wasm_host::{
    WasmContextResource, WasmEventRole, WasmListenerFlags, WasmPluginRuntime,
    WasmRegistrationResource, WasmScopeResource,
};

use super::*;

pub(super) fn routing_to_wasm_target_scope(
    routing: &Routing,
) -> Result<Option<&WasmScopeResource>, EventError> {
    match routing {
        Routing::Unscoped => Ok(None),
        Routing::Scoped(scope) => scope.wasm_scope().map(Some),
    }
}

pub(super) struct WasmPortableTransport {
    resource: WasmContextResource,
    runtime: Arc<WasmPluginRuntime>,
}

impl PortableTransport for WasmPortableTransport {
    fn invoke_raw_async(
        &self,
        service_name: &str,
        contract_fingerprint: ContractFingerprint,
        codec: WireCodec,
        method: &str,
        payload: AbiBytes,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>> {
        let res = self.resource.ops().call_service(
            service_name,
            Some(contract_fingerprint),
            codec,
            method,
            payload,
        );
        Box::pin(async move { res })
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
        let remote = self.resource.ops().service_codec_mask(service_name)?;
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
        Some(Context::from_wasm(
            self.resource.clone(),
            Arc::clone(&self.runtime),
        ))
    }
}

// ---------------------------------------------------------------------------
// Stabby & Wasm service publish helpers
// ---------------------------------------------------------------------------

pub(super) fn publish_wasm_service<S: CordisService>(
    resource: &WasmContextResource,
    runtime: &Arc<WasmPluginRuntime>,
    instance: &Arc<crate::sync_lock::FastMutex<Arc<S>>>,
) -> Result<u32, ServiceError> {
    if instance.lock().as_portable_dispatch().is_none() {
        return Err(ServiceError::new(format!(
            "service `{}` must be marked `#[cordis_service(portable)]` for Wasm publication",
            S::SERVICE_NAME
        )));
    }
    let handler_slot = Arc::clone(instance);
    let weak_runtime = Arc::downgrade(runtime);
    let ctx_resource = resource.clone();
    let cb_id = runtime
        .register_service(Arc::new(move |method, codec, payload| {
            if !S::PORTABLE_CODECS.contains(codec) {
                return Box::pin(async move {
                    Err(PluginError::with_status(
                        AbiStatusCode::CodecUnsupported,
                        format!(
                            "wire codec `{codec:?}` is not allowed by service `{}`",
                            S::SERVICE_NAME
                        ),
                    ))
                });
            }
            let Some(rt) = weak_runtime.upgrade() else {
                return Box::pin(async {
                    Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "WasmPluginRuntime has been disposed",
                    ))
                });
            };
            let wasm_ctx = Context::from_wasm(ctx_resource.clone(), rt);
            let caller = wasm_ctx.capture_caller_context();
            let svc = Arc::clone(&*handler_slot.lock());
            match svc.as_portable_dispatch() {
                Some(d) => {
                    if !d.codec_mask().contains(codec) {
                        return Box::pin(async move {
                            Err(PluginError::with_status(
                                AbiStatusCode::CodecUnsupported,
                                format!(
                                    "wire codec `{codec:?}` is not allowed by service `{}`",
                                    S::SERVICE_NAME
                                ),
                            ))
                        });
                    }
                    let fut = d.dispatch_portable_with_ctx(Some(&wasm_ctx), method, codec, payload);
                    Box::pin(crate::permissions::with_optional_caller_context(
                        caller, fut,
                    ))
                }
                None => Box::pin(async {
                    Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "service does not support portable dispatch",
                    ))
                }),
            }
        }))
        .map_err(|err| ServiceError::from_plugin_error(S::SERVICE_NAME, err))?;
    match resource.ops().provide_service(
        S::SERVICE_NAME,
        Some(S::CONTRACT_FINGERPRINT),
        S::PORTABLE_CODECS,
        cb_id,
    ) {
        Ok(reg) => {
            runtime.attach_service_registration(cb_id, reg);
            Ok(cb_id)
        }
        Err(err) => {
            runtime.unregister_service(cb_id);
            Err(ServiceError::from_plugin_error(S::SERVICE_NAME, err))
        }
    }
}

// ---------------------------------------------------------------------------
// Unified Context

#[inline]
pub(super) fn listener_options_to_wasm_flags(
    opts: crate::event::ListenerOptions,
) -> WasmListenerFlags {
    WasmListenerFlags {
        global: opts.is_global(),
        prepend: opts.is_prepend(),
        once: opts.is_once(),
    }
}

impl Context {
    /// Wraps a Wasm Component context resource and runtime.
    #[must_use]
    pub fn from_wasm(resource: WasmContextResource, runtime: Arc<WasmPluginRuntime>) -> Self {
        Self {
            backend: ContextBackend::Wasm { resource, runtime },
            container_dirs: None,
        }
    }

    pub(crate) fn wasm_context_resource(&self) -> Option<&WasmContextResource> {
        match &self.backend {
            ContextBackend::Wasm { resource, .. } => Some(resource),
            #[cfg(not(target_arch = "wasm32"))]
            _ => None,
        }
    }

    // -----------------------------------------------------------------------

    pub(super) fn resolve_wasm_service<S: CordisService>(
        &self,
        resource: &WasmContextResource,
        runtime: &Arc<WasmPluginRuntime>,
    ) -> Result<Arc<S>, ServiceError> {
        let remote = resource
            .ops()
            .service_codec_mask(S::SERVICE_NAME)
            .map_err(|err| {
                if err.status_code() == AbiStatusCode::NotFound {
                    ServiceError::NotFound {
                        service: S::SERVICE_NAME.to_owned(),
                    }
                } else {
                    ServiceError::from_plugin_error(S::SERVICE_NAME, err)
                }
            })?;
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
        let transport: Arc<dyn PortableTransport> = Arc::new(WasmPortableTransport {
            resource: resource.clone(),
            runtime: Arc::clone(runtime),
        });
        S::from_portable(transport).ok_or_else(|| {
            ServiceError::new(format!(
                "service `{}` must be marked `#[cordis_service(portable)]` for Wasm resolution",
                S::SERVICE_NAME
            ))
        })
    }

    pub(super) fn register_wasm_reply_listener(
        resource: &WasmContextResource,
        runtime: &Arc<WasmPluginRuntime>,
        event_name: &str,
        role: WasmEventRole,
        codecs: CodecMask,
        opts: crate::event::ListenerOptions,
        handler: WireReplyHandler,
    ) -> Result<EventSubscription, EventError> {
        let cb_id = runtime
            .register_event(Arc::new(move |_name, codec, payload, _origin| {
                handler(codec, payload)
            }))
            .map_err(|e| EventError::from_plugin_error(event_name, e))?;
        match resource.ops().subscribe_event(
            event_name,
            role,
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
                Err(EventError::from_plugin_error(event_name, e))
            }
        }
    }

    /// Subscribes a portable Wasm event listener directly on a Wasm context.
    pub fn subscribe_wasm_event<F>(
        &self,
        event_name: &str,
        role: WasmEventRole,
        codecs: CodecMask,
        flags: WasmListenerFlags,
        handler: F,
    ) -> PluginResult<WasmRegistrationResource>
    where
        F: Fn(
                String,
                WireCodec,
                AbiBytes,
            ) -> BoxFuture<'static, PluginResult<Option<(WireCodec, AbiBytes)>>>
            + Send
            + Sync
            + 'static,
    {
        match &self.backend {
            ContextBackend::Wasm { resource, runtime } => {
                struct EventRegistrationGuard {
                    runtime: Arc<WasmPluginRuntime>,
                    cb_id: u32,
                    inner: WasmRegistrationResource,
                }
                impl crate::wasm_host::WasmRegistrationOps for EventRegistrationGuard {
                    fn unregister(&self) -> PluginResult<()> {
                        self.runtime.unregister_event(self.cb_id);
                        self.inner.unregister()
                    }
                }
                impl Drop for EventRegistrationGuard {
                    fn drop(&mut self) {
                        self.runtime.unregister_event(self.cb_id);
                    }
                }
                let cb_id =
                    runtime.register_event(Arc::new(move |name, codec, payload, _origin| {
                        handler(name, codec, payload)
                    }))?;
                match resource
                    .ops()
                    .subscribe_event(event_name, role, codecs, cb_id, flags)
                {
                    Ok(reg) => Ok(WasmRegistrationResource::new(EventRegistrationGuard {
                        runtime: Arc::clone(runtime),
                        cb_id,
                        inner: reg,
                    })),
                    Err(e) => {
                        runtime.unregister_event(cb_id);
                        Err(e)
                    }
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            _ => Err(PluginError::with_status(
                AbiStatusCode::Unavailable,
                "subscribe_wasm_event is only supported on Wasm contexts",
            )),
        }
    }
}
