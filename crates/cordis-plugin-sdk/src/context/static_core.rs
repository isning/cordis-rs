//! Static in-process `cordis_core::Context` bridge helpers (`host-static` feature).

use core::any::Any;
use std::sync::Arc;

use cordis_plugin_abi::bytes::{AbiBytes, AbiStr};
use cordis_plugin_abi::stabby_v1::{AbiEnvelope, AbiOwnedPtr};
use cordis_plugin_abi::v1::{AbiOutcome, AbiStatusCode, CodecMask, ContractFingerprint, WireCodec};

use crate::BoxFuture;
use crate::error::{PluginError, PluginResult, ServiceError};
use crate::event::select_event_codec;
use crate::portable_codec::{PortableDispatch, PortableTransport};

use super::*;

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub(super) trait DirectPublicationOps<S>: Send + Sync {
    fn set(&self, svc: Arc<S>) -> Result<(), ServiceError>;
    fn remove(self: Box<Self>) -> Result<(), ServiceError>;
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
impl<S: cordis_core::Service> DirectPublicationOps<S>
    for cordis_core::service::ServicePublication<S>
{
    fn set(&self, svc: Arc<S>) -> Result<(), ServiceError> {
        Self::set(self, svc).map_err(|e| ServiceError::new(e.to_string()))
    }

    fn remove(self: Box<Self>) -> Result<(), ServiceError> {
        (*self)
            .remove()
            .map_err(|e| ServiceError::new(e.to_string()))
    }
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub(super) enum StaticPublicationSlot<S: CordisService> {
    /// Holds a typed direct static publication without `Any` downcasting.
    Direct(Box<dyn DirectPublicationOps<S>>),
    /// Holds the bridged handle returned by `NativeBridgeService::provide_service`.
    Bridged(cordis_plugin_abi::core_bridge::BridgedPublicationHandle),
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub(super) fn build_static_provide_request<S: CordisService + cordis_core::Service>(
    ctx: &cordis_core::Context,
    svc_arc: &Arc<S>,
) -> cordis_plugin_abi::core_bridge::ProvideServiceRequest {
    cordis_plugin_abi::core_bridge::ProvideServiceRequest {
        name: S::SERVICE_NAME.to_owned(),
        static_native: Some(cordis_plugin_abi::core_bridge::StaticNativeLaneSpec {
            type_id: core::any::TypeId::of::<S>(),
            value: Arc::clone(svc_arc) as Arc<dyn Any + Send + Sync>,
        }),
        native_abi: None,
        portable: {
            let (mask, state, dispatch) =
                build_portable_dispatch_parts(svc_arc, Context::from_core(ctx.clone()));
            dispatch.map(
                |dispatch| cordis_plugin_abi::core_bridge::PortableLaneSpec {
                    contract_fingerprint: Some(S::CONTRACT_FINGERPRINT),
                    codec_mask: mask,
                    state,
                    dispatch,
                },
            )
        },
    }
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub(super) fn provide_static_slot<S: CordisService + cordis_core::Service>(
    ctx: &cordis_core::Context,
    service: S,
) -> Result<StaticPublicationSlot<S>, ServiceError> {
    let svc_arc = Arc::new(service);
    if let Ok(bridge) = ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>() {
        let req = build_static_provide_request(ctx, &svc_arc);
        let handle = bridge
            .ops()
            .provide_service(ctx, req)
            .map_err(|e| ServiceError::from_abi_error(S::SERVICE_NAME, e))?;
        return Ok(StaticPublicationSlot::Bridged(handle));
    }
    let pub_handle = ctx
        .provide(svc_arc)
        .map_err(|e| ServiceError::new(e.to_string()))?;
    Ok(StaticPublicationSlot::Direct(Box::new(pub_handle)))
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub(super) struct StaticBridgePortableTransport {
    pub(super) ctx: cordis_core::Context,
    pub(super) bridge: Arc<cordis_plugin_abi::core_bridge::NativeBridgeService>,
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
impl PortableTransport for StaticBridgePortableTransport {
    fn invoke_raw_async(
        &self,
        service_name: &str,
        contract_fingerprint: ContractFingerprint,
        codec: WireCodec,
        method: &str,
        payload: AbiBytes,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>> {
        let fut = self.bridge.ops().call_portable(
            &self.ctx,
            cordis_plugin_abi::core_bridge::CallPortableRequest {
                name: service_name,
                contract_fingerprint: Some(contract_fingerprint),
                codec,
                method,
                payload,
            },
        );
        Box::pin(async move {
            match fut.await {
                AbiOutcome::Ok(env) => Ok((env.codec, env.payload)),
                AbiOutcome::Err(e) => Err(PluginError::from(e)),
                AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                    "host call_portable panicked: {}",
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
        let remote = self
            .bridge
            .ops()
            .portable_service_codec_mask(&self.ctx, service_name)
            .map_err(PluginError::from)?;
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
        Some(Context::from_core(self.ctx.clone()))
    }
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub(super) fn build_portable_dispatch_parts<S: CordisService>(
    svc_arc: &Arc<S>,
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

    if let Some(disp) = svc_arc.as_portable_dispatch() {
        let mask = disp.codec_mask();
        struct ArcDispatch<T: CordisService>(Arc<T>);
        impl<T: CordisService> PortableDispatch for ArcDispatch<T> {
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
                match self.0.as_portable_dispatch() {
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
            dispatch: Arc::new(ArcDispatch(Arc::clone(svc_arc))),
        };
        (mask, AbiOwnedPtr::new(st), Some(dispatch_trampoline as _))
    } else {
        (CodecMask::EMPTY, AbiOwnedPtr::null(), None)
    }
}
