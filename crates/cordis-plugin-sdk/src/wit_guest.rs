//! Wasm Component Model (`cordis:plugin@0.4.0`) guest macro & single-source WIT.
//!
//! Re-exports [`CORDIS_PLUGIN_WIT`] and [`with_cordis_plugin_wit`] from
//! `cordis-plugin-abi`, and provides [`crate::export_wasm_component_guest!`],
//! which expands `::wit_bindgen::generate!` inside a single-threaded `wasm32`
//! plugin crate to export `cordis:plugin/guest@0.4.0` and bridge
//! `cordis:plugin/host@0.4.0` resources to [`crate::wasm_host::WasmHostOps`]
//! and [`crate::entry::WasmGuestPlugin`] with zero `std::any::Any` downcasting.

pub use cordis_plugin_abi::{CORDIS_PLUGIN_WIT, with_cordis_plugin_wit};

/// Exports the `cordis:plugin/guest@0.4.0` WIT Component Model guest interface
/// for a [`crate::CordisPluginEntry`] type on single-threaded `wasm32`.
///
/// Invoked automatically by [`crate::export_plugin!`] on `wasm32` targets.
/// Downstream `wasm32` plugin crates should depend on `wit-bindgen` under
/// `[target.'cfg(target_arch = "wasm32")'.dependencies]`.
#[macro_export]
macro_rules! export_wasm_component_guest {
    ($plugin:ty $(,)?) => {
        #[cfg(not(target_arch = "wasm32"))]
        compile_error!("`export_wasm_component_guest!` can only be expanded on `wasm32` targets");

        #[cfg(target_feature = "atomics")]
        compile_error!(
            "`export_wasm_component_guest!` requires single-threaded `wasm32` without `+atomics`"
        );

        #[doc(hidden)]
        type __CordisWasmExportedPlugin = $plugin;

        #[doc(hidden)]
        mod __cordis_wit_bindings {
            use super::__CordisWasmExportedPlugin;
            use ::core::num::NonZeroU64;
            use ::std::sync::{Arc, OnceLock};

            use $crate::error::{PluginError, PluginResult};
            use $crate::permissions::ContainerDirKind;
            use $crate::wasm_host::{
                TypedHandleSlab, WasmCloseReason, WasmContextResource, WasmEventRole, WasmHostOps,
                WasmListenerFlags, WasmPluginDescriptor, WasmPortableServiceEntry,
                WasmRegistrationOps, WasmRegistrationResource, WasmScopeResource,
                WasmServiceRealmResource, WasmStreamRxOps, WasmStreamRxResource, WasmStreamTxOps,
                WasmStreamTxResource,
            };
            use $crate::{
                AbiBytes, AbiStatusCode, CodecMask, ContractFingerprint, LogLevel, WireCodec,
            };

            $crate::wit_guest::with_cordis_plugin_wit!(::wit_bindgen::generate, {
                world: "plugin",
            });

            use self::cordis::plugin::host as wit_host;
            use self::cordis::plugin::types as wit_types;
            use self::exports::cordis::plugin::guest::Guest as WitGuest;

            struct WasmThreadBound<T>(T);
            // SAFETY: Enforced at compile time above (`target_arch = "wasm32"` and
            // `not(target_feature = "atomics")`).
            unsafe impl<T> Send for WasmThreadBound<T> {}
            // SAFETY: Same single-threaded `wasm32` invariant as `Send`.
            unsafe impl<T> Sync for WasmThreadBound<T> {}

            static REALM_SLAB: OnceLock<TypedHandleSlab<WasmThreadBound<wit_host::ServiceRealm>>> =
                OnceLock::new();
            static SCOPE_SLAB: OnceLock<TypedHandleSlab<WasmThreadBound<wit_host::Scope>>> =
                OnceLock::new();

            fn realm_slab() -> &'static TypedHandleSlab<WasmThreadBound<wit_host::ServiceRealm>> {
                REALM_SLAB.get_or_init(TypedHandleSlab::new)
            }

            fn scope_slab() -> &'static TypedHandleSlab<WasmThreadBound<wit_host::Scope>> {
                SCOPE_SLAB.get_or_init(TypedHandleSlab::new)
            }

            fn codec_to_wit(c: WireCodec) -> wit_types::Codec {
                match c {
                    WireCodec::Json => wit_types::Codec::Json,
                    WireCodec::Cbor => wit_types::Codec::Cbor,
                    WireCodec::Rkyv => wit_types::Codec::Rkyv,
                    WireCodec::Postcard => wit_types::Codec::Postcard,
                }
            }

            fn codec_from_wit(c: wit_types::Codec) -> WireCodec {
                match c {
                    wit_types::Codec::Json => WireCodec::Json,
                    wit_types::Codec::Cbor => WireCodec::Cbor,
                    wit_types::Codec::Rkyv => WireCodec::Rkyv,
                    wit_types::Codec::Postcard => WireCodec::Postcard,
                }
            }

            fn codec_mask_to_wit(mask: CodecMask) -> Vec<wit_types::Codec> {
                let mut out = Vec::with_capacity(4);
                for c in [
                    WireCodec::Rkyv,
                    WireCodec::Postcard,
                    WireCodec::Cbor,
                    WireCodec::Json,
                ] {
                    if mask.contains(c) {
                        out.push(codec_to_wit(c));
                    }
                }
                out
            }

            fn codec_mask_from_wit_list(list: &[wit_types::Codec]) -> CodecMask {
                let mut bits = 0u8;
                for &c in list {
                    bits |= codec_from_wit(c).bit();
                }
                CodecMask::from_bits(bits).unwrap_or(CodecMask::EMPTY)
            }

            fn listener_flags_to_wit(flags: WasmListenerFlags) -> wit_types::ListenerFlags {
                let mut wf = wit_types::ListenerFlags::empty();
                if flags.global {
                    wf |= wit_types::ListenerFlags::GLOBAL;
                }
                if flags.prepend {
                    wf |= wit_types::ListenerFlags::PREPEND;
                }
                if flags.once {
                    wf |= wit_types::ListenerFlags::ONCE;
                }
                wf
            }

            fn status_to_wit(s: AbiStatusCode) -> wit_types::StatusCode {
                match s {
                    AbiStatusCode::Ok => wit_types::StatusCode::Ok,
                    AbiStatusCode::InvalidArg => wit_types::StatusCode::InvalidArg,
                    AbiStatusCode::NotFound => wit_types::StatusCode::NotFound,
                    AbiStatusCode::PermissionDenied => wit_types::StatusCode::PermissionDenied,
                    AbiStatusCode::Timeout => wit_types::StatusCode::Timeout,
                    AbiStatusCode::Cancelled => wit_types::StatusCode::Cancelled,
                    AbiStatusCode::BackpressureFull => wit_types::StatusCode::BackpressureFull,
                    AbiStatusCode::QuotaExceeded => wit_types::StatusCode::QuotaExceeded,
                    AbiStatusCode::Draining => wit_types::StatusCode::Draining,
                    AbiStatusCode::Internal => wit_types::StatusCode::Internal,
                    AbiStatusCode::AbiMismatch => wit_types::StatusCode::AbiMismatch,
                    AbiStatusCode::Unavailable => wit_types::StatusCode::Unavailable,
                    AbiStatusCode::CodecUnsupported => wit_types::StatusCode::CodecUnsupported,
                    AbiStatusCode::PolledAfterCompletion => {
                        wit_types::StatusCode::PolledAfterCompletion
                    }
                    AbiStatusCode::CodecChanged => wit_types::StatusCode::CodecChanged,
                }
            }

            fn status_from_wit(s: wit_types::StatusCode) -> AbiStatusCode {
                match s {
                    wit_types::StatusCode::Ok => AbiStatusCode::Ok,
                    wit_types::StatusCode::InvalidArg => AbiStatusCode::InvalidArg,
                    wit_types::StatusCode::NotFound => AbiStatusCode::NotFound,
                    wit_types::StatusCode::PermissionDenied => AbiStatusCode::PermissionDenied,
                    wit_types::StatusCode::Timeout => AbiStatusCode::Timeout,
                    wit_types::StatusCode::Cancelled => AbiStatusCode::Cancelled,
                    wit_types::StatusCode::BackpressureFull => AbiStatusCode::BackpressureFull,
                    wit_types::StatusCode::QuotaExceeded => AbiStatusCode::QuotaExceeded,
                    wit_types::StatusCode::Draining => AbiStatusCode::Draining,
                    wit_types::StatusCode::Internal => AbiStatusCode::Internal,
                    wit_types::StatusCode::AbiMismatch => AbiStatusCode::AbiMismatch,
                    wit_types::StatusCode::Unavailable => AbiStatusCode::Unavailable,
                    wit_types::StatusCode::CodecUnsupported => AbiStatusCode::CodecUnsupported,
                    wit_types::StatusCode::PolledAfterCompletion => {
                        AbiStatusCode::PolledAfterCompletion
                    }
                    wit_types::StatusCode::CodecChanged => AbiStatusCode::CodecChanged,
                }
            }

            fn error_to_wit(err: PluginError) -> wit_types::PluginError {
                let status = status_to_wit(err.status_code());
                let code = if err.code.is_empty() {
                    err.status_code().default_code().to_owned()
                } else {
                    err.code
                };
                wit_types::PluginError {
                    status,
                    code,
                    message: err.message,
                }
            }

            fn error_from_wit(err: wit_types::PluginError) -> PluginError {
                let status = status_from_wit(err.status);
                PluginError {
                    status: status as u32,
                    code: if err.code.is_empty() {
                        status.default_code().to_owned()
                    } else {
                        err.code
                    },
                    message: err.message,
                }
            }

            fn portable_entry_from_wit(
                e: wit_types::PortableServiceEntry,
            ) -> PluginResult<WasmPortableServiceEntry> {
                let contract_fingerprint = match e.contract_fingerprint {
                    Some(0) => {
                        return Err(PluginError::with_status(
                            AbiStatusCode::InvalidArg,
                            "portable service contract_fingerprint cannot be zero",
                        ));
                    }
                    Some(nz) => NonZeroU64::new(nz).map(ContractFingerprint),
                    None => None,
                };
                Ok(WasmPortableServiceEntry {
                    name: e.name,
                    codecs: codec_mask_from_wit_list(&e.codecs),
                    contract_fingerprint,
                })
            }

            struct WitReg(WasmThreadBound<wit_host::Registration>);
            impl WasmRegistrationOps for WitReg {
                fn unregister(&self) -> PluginResult<()> {
                    self.0.0.unregister().map_err(error_from_wit)
                }
            }

            struct WitTx(WasmThreadBound<wit_host::StreamTx>);
            impl WasmStreamTxOps for WitTx {
                fn send(&self, codec: WireCodec, payload: AbiBytes) -> PluginResult<()> {
                    self.0
                        .0
                        .send(codec_to_wit(codec), payload.as_slice())
                        .map_err(error_from_wit)
                }
                fn close(&self) -> PluginResult<()> {
                    self.0.0.close().map_err(error_from_wit)
                }
            }

            struct WitRx(WasmThreadBound<wit_host::StreamRx>);
            impl WasmStreamRxOps for WitRx {
                fn recv(&self) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
                    self.0
                        .0
                        .recv()
                        .map(|opt| {
                            opt.map(|f| (codec_from_wit(f.codec), AbiBytes::from_slice(&f.payload)))
                        })
                        .map_err(error_from_wit)
                }
                fn grant(&self, credit: u32) -> PluginResult<()> {
                    self.0.0.grant(credit).map_err(error_from_wit)
                }
                fn close(&self) -> PluginResult<()> {
                    self.0.0.close().map_err(error_from_wit)
                }
                fn export(&self) -> PluginResult<(u64, u64)> {
                    self.0.0.export().map_err(error_from_wit)
                }
            }

            struct WitCtx(WasmThreadBound<wit_host::Context>);
            impl WitCtx {
                fn into_resource(ctx: wit_host::Context) -> WasmContextResource {
                    WasmContextResource::new(Arc::new(Self(WasmThreadBound(ctx))))
                }
            }

            impl WasmHostOps for WitCtx {
                fn generation(&self) -> u64 {
                    self.0.0.generation()
                }
                fn provide_service(
                    &self,
                    service_name: &str,
                    fp: Option<ContractFingerprint>,
                    codecs: CodecMask,
                    cb_id: u32,
                ) -> PluginResult<WasmRegistrationResource> {
                    let c = codec_mask_to_wit(codecs);
                    let r = self
                        .0
                        .0
                        .provide_service(
                            service_name,
                            fp.map(ContractFingerprint::as_u64),
                            &c,
                            cb_id,
                        )
                        .map_err(error_from_wit)?;
                    Ok(WasmRegistrationResource::new(WitReg(WasmThreadBound(r))))
                }
                fn service_codec_mask(&self, service_name: &str) -> PluginResult<CodecMask> {
                    let bits = self
                        .0
                        .0
                        .service_codec_mask(service_name)
                        .map_err(error_from_wit)?;
                    CodecMask::from_bits(bits).ok_or_else(|| {
                        PluginError::with_status(
                            AbiStatusCode::CodecUnsupported,
                            format!("host returned unknown service codec mask bits {bits:#04x}"),
                        )
                    })
                }
                fn list_portable_services(&self) -> PluginResult<Vec<WasmPortableServiceEntry>> {
                    let raw = self.0.0.list_portable_services().map_err(error_from_wit)?;
                    raw.into_iter().map(portable_entry_from_wit).collect()
                }
                fn observe_portable_services(
                    &self,
                    callback_id: u32,
                ) -> PluginResult<WasmRegistrationResource> {
                    let reg = self
                        .0
                        .0
                        .observe_portable_services(callback_id)
                        .map_err(error_from_wit)?;
                    Ok(WasmRegistrationResource::new(WitReg(WasmThreadBound(reg))))
                }
                fn call_service(
                    &self,
                    service_name: &str,
                    fp: Option<ContractFingerprint>,
                    codec: WireCodec,
                    method: &str,
                    payload: AbiBytes,
                ) -> PluginResult<(WireCodec, AbiBytes)> {
                    let e = self
                        .0
                        .0
                        .call_service(
                            service_name,
                            fp.map(ContractFingerprint::as_u64),
                            codec_to_wit(codec),
                            method,
                            payload.as_slice(),
                        )
                        .map_err(error_from_wit)?;
                    Ok((codec_from_wit(e.codec), AbiBytes::from_slice(&e.payload)))
                }
                fn subscribe_event(
                    &self,
                    event_name: &str,
                    role: WasmEventRole,
                    codecs: CodecMask,
                    cb_id: u32,
                    flags: WasmListenerFlags,
                ) -> PluginResult<WasmRegistrationResource> {
                    let c = codec_mask_to_wit(codecs);
                    let r = match role {
                        WasmEventRole::Observer => wit_types::EventRole::Observer,
                        WasmEventRole::Responder => wit_types::EventRole::Responder,
                        WasmEventRole::Mapper => wit_types::EventRole::Mapper,
                    };
                    let reg = self
                        .0
                        .0
                        .subscribe_event(event_name, r, &c, cb_id, listener_flags_to_wit(flags))
                        .map_err(error_from_wit)?;
                    Ok(WasmRegistrationResource::new(WitReg(WasmThreadBound(reg))))
                }
                fn subscribe_event_prefix(
                    &self,
                    prefix: &str,
                    codecs: CodecMask,
                    cb_id: u32,
                    flags: WasmListenerFlags,
                ) -> PluginResult<WasmRegistrationResource> {
                    let c = codec_mask_to_wit(codecs);
                    let reg = self
                        .0
                        .0
                        .subscribe_event_prefix(
                            prefix,
                            &c,
                            cb_id,
                            listener_flags_to_wit(flags),
                        )
                        .map_err(error_from_wit)?;
                    Ok(WasmRegistrationResource::new(WitReg(WasmThreadBound(reg))))
                }
                fn event_codec_mask(
                    &self,
                    event_name: &str,
                    target_scope: Option<&WasmScopeResource>,
                ) -> CodecMask {
                    let bits = match target_scope {
                        None => self.0.0.event_codec_mask(event_name, None),
                        Some(sc) => match scope_slab().with(sc.lease(), |s| {
                            self.0.0.event_codec_mask(event_name, Some(&s.0))
                        }) {
                            Ok(b) => b,
                            Err(_) => return CodecMask::EMPTY,
                        },
                    };
                    CodecMask::from_bits(bits & CodecMask::ALL.bits()).unwrap_or(CodecMask::EMPTY)
                }
                fn emit_event(
                    &self,
                    event_name: &str,
                    target_scope: Option<&WasmScopeResource>,
                    codec: WireCodec,
                    payload: AbiBytes,
                    origin_tag: Option<u64>,
                ) -> PluginResult<()> {
                    match target_scope {
                        None => self
                            .0
                            .0
                            .emit_event(
                                event_name,
                                None,
                                codec_to_wit(codec),
                                payload.as_slice(),
                                origin_tag,
                            )
                            .map_err(error_from_wit),
                        Some(sc) => scope_slab().with(sc.lease(), |s| {
                            self.0
                                .0
                                .emit_event(
                                    event_name,
                                    Some(&s.0),
                                    codec_to_wit(codec),
                                    payload.as_slice(),
                                    origin_tag,
                                )
                                .map_err(error_from_wit)
                        })?,
                    }
                }
                fn query_event(
                    &self,
                    event_name: &str,
                    target_scope: Option<&WasmScopeResource>,
                    codec: WireCodec,
                    payload: AbiBytes,
                    origin_tag: Option<u64>,
                ) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
                    let res = match target_scope {
                        None => self
                            .0
                            .0
                            .query_event(
                                event_name,
                                None,
                                codec_to_wit(codec),
                                payload.as_slice(),
                                origin_tag,
                            )
                            .map_err(error_from_wit)?,
                        Some(sc) => scope_slab()
                            .with(sc.lease(), |s| {
                                self.0.0.query_event(
                                    event_name,
                                    Some(&s.0),
                                    codec_to_wit(codec),
                                    payload.as_slice(),
                                    origin_tag,
                                )
                            })?
                            .map_err(error_from_wit)?,
                    };
                    Ok(res.map(|e| (codec_from_wit(e.codec), AbiBytes::from_slice(&e.payload))))
                }
                fn waterfall_event(
                    &self,
                    event_name: &str,
                    target_scope: Option<&WasmScopeResource>,
                    codec: WireCodec,
                    payload: AbiBytes,
                    origin_tag: Option<u64>,
                ) -> PluginResult<(WireCodec, AbiBytes)> {
                    let e = match target_scope {
                        None => self
                            .0
                            .0
                            .waterfall_event(
                                event_name,
                                None,
                                codec_to_wit(codec),
                                payload.as_slice(),
                                origin_tag,
                            )
                            .map_err(error_from_wit)?,
                        Some(sc) => scope_slab()
                            .with(sc.lease(), |s| {
                                self.0.0.waterfall_event(
                                    event_name,
                                    Some(&s.0),
                                    codec_to_wit(codec),
                                    payload.as_slice(),
                                    origin_tag,
                                )
                            })?
                            .map_err(error_from_wit)?,
                    };
                    Ok((codec_from_wit(e.codec), AbiBytes::from_slice(&e.payload)))
                }
                fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource> {
                    let r = wit_host::new_service_realm().map_err(error_from_wit)?;
                    Ok(WasmServiceRealmResource::from_lease(
                        realm_slab().insert(WasmThreadBound(r)),
                    ))
                }
                fn with_isolated_service(
                    &self,
                    service_name: &str,
                ) -> PluginResult<WasmContextResource> {
                    self.0
                        .0
                        .with_isolated_service(service_name)
                        .map(Self::into_resource)
                        .map_err(error_from_wit)
                }
                fn with_service_realms(
                    &self,
                    mappings: &[(&str, &WasmServiceRealmResource)],
                ) -> PluginResult<WasmContextResource> {
                    let leases: Vec<_> = mappings.iter().map(|(_, r)| r.lease()).collect();
                    realm_slab().with_many(&leases, |realms| {
                        let wit_m: Vec<_> = mappings
                            .iter()
                            .zip(realms.iter())
                            .map(|((name, _), wr)| wit_host::RealmMapping {
                                service_name: (*name).to_owned(),
                                realm: &wr.0,
                            })
                            .collect();
                        self.0
                            .0
                            .with_service_realms(&wit_m)
                            .map(Self::into_resource)
                            .map_err(error_from_wit)
                    })?
                }
                fn scope(&self) -> PluginResult<WasmScopeResource> {
                    let s = self.0.0.scope().map_err(error_from_wit)?;
                    Ok(WasmScopeResource::from_lease(
                        scope_slab().insert(WasmThreadBound(s)),
                    ))
                }
                fn with_child_scope(&self) -> PluginResult<WasmContextResource> {
                    self.0
                        .0
                        .with_child_scope()
                        .map(Self::into_resource)
                        .map_err(error_from_wit)
                }
                fn log(&self, level: LogLevel, target: &str, message: &str) {
                    let l = match level {
                        LogLevel::Error => wit_types::LogLevel::Error,
                        LogLevel::Warn => wit_types::LogLevel::Warn,
                        LogLevel::Info => wit_types::LogLevel::Info,
                        LogLevel::Debug => wit_types::LogLevel::Debug,
                        LogLevel::Trace => wit_types::LogLevel::Trace,
                    };
                    self.0.0.log(l, target, message);
                }
                fn caller_plugin_id(&self) -> Option<String> {
                    self.0.0.caller_plugin_id()
                }
                fn caller_has_permission(&self, permission_id: &str) -> bool {
                    self.0.0.caller_has_permission(permission_id)
                }
                fn container_dir(&self, kind: ContainerDirKind) -> PluginResult<String> {
                    let k = match kind {
                        ContainerDirKind::Data => wit_types::ContainerDirKind::Data,
                        ContainerDirKind::Cache => wit_types::ContainerDirKind::Cache,
                        ContainerDirKind::Tmp => wit_types::ContainerDirKind::Tmp,
                    };
                    self.0.0.container_dir(k).map_err(error_from_wit)
                }
                fn stream_open(
                    &self,
                    initial_credit: u32,
                ) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> {
                    let p = self.0.0.stream_open(initial_credit).map_err(error_from_wit)?;
                    Ok((
                        WasmStreamTxResource::new(WitTx(WasmThreadBound(p.tx))),
                        WasmStreamRxResource::new(WitRx(WasmThreadBound(p.rx))),
                    ))
                }
                fn attach_stream_rx(
                    &self,
                    rx_handle: u64,
                    transfer_token: u64,
                ) -> PluginResult<WasmStreamRxResource> {
                    let rx = self
                        .0
                        .0
                        .attach_stream_rx(rx_handle, transfer_token)
                        .map_err(error_from_wit)?;
                    Ok(WasmStreamRxResource::new(WitRx(WasmThreadBound(rx))))
                }
                fn rollback_stream_rx(
                    &self,
                    rx_handle: u64,
                    transfer_token: u64,
                ) -> PluginResult<()> {
                    self.0
                        .0
                        .rollback_stream_rx(rx_handle, transfer_token)
                        .map_err(error_from_wit)
                }
            }

            struct ComponentGuest;
            static GUEST: OnceLock<
                $crate::entry::WasmGuestPlugin<__CordisWasmExportedPlugin>,
            > = OnceLock::new();

            fn guest() -> &'static $crate::entry::WasmGuestPlugin<__CordisWasmExportedPlugin> {
                GUEST.get_or_init($crate::entry::WasmGuestPlugin::<__CordisWasmExportedPlugin>::new)
            }

            impl WitGuest for ComponentGuest {
                fn descriptor() -> wit_types::PluginDescriptor {
                    let d: WasmPluginDescriptor = guest().descriptor();
                    wit_types::PluginDescriptor {
                        id: d.id,
                        name: d.name,
                        version: d.version,
                        codecs: d.codecs.into_iter().map(codec_to_wit).collect(),
                        inject: d.inject,
                        permissions_json: d.permissions_json,
                        locales: d.locales,
                    }
                }

                fn activate(
                    ctx: wit_host::Context,
                    config_codec: wit_types::Codec,
                    config: Vec<u8>,
                ) -> Result<(), wit_types::PluginError> {
                    let res = WitCtx::into_resource(ctx);
                    let codec = codec_from_wit(config_codec);
                    guest().init(res, codec, &config).map_err(error_to_wit)
                }

                fn rehydrate(
                    ctx: wit_host::Context,
                    config_codec: wit_types::Codec,
                    config: Vec<u8>,
                ) -> Result<(), wit_types::PluginError> {
                    let res = WitCtx::into_resource(ctx);
                    let codec = codec_from_wit(config_codec);
                    guest().rehydrate(res, codec, &config).map_err(error_to_wit)
                }

                fn invoke_service(
                    callback_id: u32,
                    request: wit_types::ServiceEnvelope,
                ) -> Result<wit_types::ServiceEnvelope, wit_types::PluginError> {
                    let codec = codec_from_wit(request.codec);
                    let payload = AbiBytes::from_slice(&request.payload);
                    let out = guest()
                        .invoke_service(callback_id, request.method.clone(), codec, payload)
                        .map_err(error_to_wit)?;
                    Ok(wit_types::ServiceEnvelope {
                        codec: request.codec,
                        method: request.method,
                        payload: out.as_slice().to_vec(),
                    })
                }

                fn invoke_event(
                    callback_id: u32,
                    event: wit_types::EventEnvelope,
                ) -> Result<Option<wit_types::EventEnvelope>, wit_types::PluginError> {
                    let codec = codec_from_wit(event.codec);
                    let payload = AbiBytes::from_slice(&event.payload);
                    let origin_tag = event.origin_tag;
                    let out = guest()
                        .invoke_event(
                            callback_id,
                            event.event_name.clone(),
                            codec,
                            payload,
                            origin_tag,
                        )
                        .map_err(error_to_wit)?;
                    Ok(out.map(|(c, b)| wit_types::EventEnvelope {
                        codec: codec_to_wit(c),
                        event_name: event.event_name,
                        payload: b.as_slice().to_vec(),
                        origin_tag,
                    }))
                }

                fn on_portable_service_change(
                    callback_id: u32,
                    service_name: String,
                    entry: Option<wit_types::PortableServiceEntry>,
                ) -> Result<(), wit_types::PluginError> {
                    let mapped = entry
                        .map(portable_entry_from_wit)
                        .transpose()
                        .map_err(error_to_wit)?;
                    guest()
                        .on_portable_service_change(callback_id, service_name, mapped)
                        .map_err(error_to_wit)
                }

                fn dispose(reason: wit_types::CloseReason) -> Result<(), wit_types::PluginError> {
                    let r = match reason {
                        wit_types::CloseReason::Dispose => WasmCloseReason::Dispose,
                        wit_types::CloseReason::Rollback => WasmCloseReason::Rollback,
                        wit_types::CloseReason::Cancel => WasmCloseReason::Cancel,
                        wit_types::CloseReason::Trap => WasmCloseReason::Trap,
                    };
                    guest().dispose(r).map_err(error_to_wit)
                }
            }

            export!(ComponentGuest);
        }
    };
}
