//! Wasm Component Model (`cordis:plugin@0.3.0`) guest macro & embedded WIT.
//!
//! Exposes [`CORDIS_PLUGIN_WIT`] (the canonical `cordis:plugin@0.3.0` WIT
//! definition) and [`crate::export_wasm_component_guest!`], which expands
//! `::wit_bindgen::generate!` inside a `wasm32` plugin crate to export
//! `cordis:plugin/guest@0.3.0` and bridge `cordis:plugin/host@0.3.0` resources
//! to [`crate::wasm_host::WasmHostOps`] and [`crate::entry::WasmGuestPlugin`].

/// Canonical `cordis:plugin@0.3.0` WIT world definition bundled with the SDK.
pub const CORDIS_PLUGIN_WIT: &str = include_str!("../../cordis-plugin-abi/wit/cordis-plugin.wit");

/// Exports the `cordis:plugin/guest@0.3.0` WIT Component Model guest interface
/// for a [`crate::CordisPluginEntry`] type on `wasm32`.
///
/// Invoked automatically by [`crate::export_plugin!`] on `wasm32` targets.
/// Downstream `wasm32` plugin crates should depend on `wit-bindgen` under
/// `[target.'cfg(target_arch = "wasm32")'.dependencies]`.
#[macro_export]
macro_rules! export_wasm_component_guest {
    ($plugin:ty $(,)?) => {
        #[doc(hidden)]
        type __CordisWasmExportedPlugin = $plugin;

        #[doc(hidden)]
        mod __cordis_wit_bindings {
            use super::__CordisWasmExportedPlugin;
            use ::std::any::Any;
            use ::std::sync::Arc;

            use $crate::error::{PluginError, PluginResult};
            use $crate::permissions::ContainerDirKind;
            use $crate::wasm_host::{
                WasmCloseReason, WasmContextResource, WasmEventRole, WasmHostOps,
                WasmListenerFlags, WasmLogLevel, WasmPluginDescriptor, WasmRegistrationOps,
                WasmRegistrationResource, WasmScopeOps, WasmScopeResource, WasmServiceRealmOps,
                WasmServiceRealmResource, WasmStreamRxOps, WasmStreamRxResource, WasmStreamTxOps,
                WasmStreamTxResource,
            };
            use $crate::{AbiBytes, AbiStatusCode, CodecMask, ContractFingerprint, WireCodec};

            ::wit_bindgen::generate!({
                inline: r#"
package cordis:plugin@0.3.0;

interface types {
    enum codec { json, cbor, rkyv, postcard }
    enum status-code {
        ok, invalid-arg, not-found, permission-denied, timeout, cancelled,
        backpressure-full, quota-exceeded, draining, internal, abi-mismatch,
        unavailable, codec-unsupported, polled-after-completion, codec-changed,
    }
    enum event-role { observer, responder, mapper, around }
    flags listener-flags { global, prepend, once }
    enum log-level { error, warn, info, debug, trace }
    enum container-dir-kind { data, cache, tmp }
    enum close-reason { dispose, rollback, cancel, trap }
    record service-envelope { codec: codec, method: string, payload: list<u8> }
    record event-envelope { codec: codec, event-name: string, payload: list<u8> }
    record stream-frame { codec: codec, payload: list<u8> }
    record plugin-error { status: status-code, code: string, message: string }
    record plugin-descriptor {
        id: string, name: string, version: string, codecs: list<codec>,
        inject: list<string>, permissions-json: string, locales: string,
    }
}

interface host {
    use types.{
        codec, container-dir-kind, event-envelope, event-role, listener-flags,
        log-level, plugin-error, service-envelope, stream-frame,
    };
    resource registration { unregister: func() -> result<_, plugin-error>; }
    resource service-realm;
    resource scope;
    record realm-mapping { service-name: string, realm: borrow<service-realm> }
    resource stream-tx {
        send: func(codec: codec, payload: list<u8>) -> result<_, plugin-error>;
        close: func() -> result<_, plugin-error>;
    }
    resource stream-rx {
        recv: func() -> result<option<stream-frame>, plugin-error>;
        grant: func(credit: u32) -> result<_, plugin-error>;
        close: func() -> result<_, plugin-error>;
    }
    record stream-pair { tx: stream-tx, rx: stream-rx }
    resource context {
        generation: func() -> u64;
        provide-service: func(service-name: string, contract-fingerprint: u64, codecs: list<codec>, callback-id: u32) -> result<registration, plugin-error>;
        negotiate-service-codec: func(service-name: string, contract-fingerprint: u64, preferred-codecs: list<codec>) -> result<codec, plugin-error>;
        call-service: func(service-name: string, contract-fingerprint: u64, codec: codec, method: string, payload: list<u8>) -> result<service-envelope, plugin-error>;
        subscribe-event: func(event-name: string, role: event-role, codecs: list<codec>, callback-id: u32, %flags: listener-flags) -> result<registration, plugin-error>;
        emit-event: func(event-name: string, scoped: bool, codec: codec, payload: list<u8>, origin-tag: option<u64>) -> result<_, plugin-error>;
        query-event: func(event-name: string, scoped: bool, codec: codec, payload: list<u8>, origin-tag: option<u64>) -> result<option<event-envelope>, plugin-error>;
        waterfall-event: func(event-name: string, scoped: bool, codec: codec, payload: list<u8>, origin-tag: option<u64>) -> result<event-envelope, plugin-error>;
        with-isolated-service: func(service-name: string) -> result<context, plugin-error>;
        with-service-realms: func(mappings: list<realm-mapping>) -> result<context, plugin-error>;
        scope: func() -> result<scope, plugin-error>;
        with-child-scope: func() -> result<context, plugin-error>;
        log: func(level: log-level, target: string, message: string);
        caller-plugin-id: func() -> option<string>;
        caller-has-permission: func(permission-id: string) -> bool;
        container-dir: func(kind: container-dir-kind) -> result<string, plugin-error>;
        stream-open: func(initial-credit: u32) -> result<stream-pair, plugin-error>;
    }
    new-service-realm: func() -> result<service-realm, plugin-error>;
}

interface guest {
    use host.{context};
    use types.{close-reason, codec, event-envelope, plugin-descriptor, plugin-error, service-envelope};
    descriptor: func() -> plugin-descriptor;
    activate: func(ctx: context, config-codec: codec, config: list<u8>) -> result<_, plugin-error>;
    invoke-service: func(callback-id: u32, request: service-envelope) -> result<service-envelope, plugin-error>;
    invoke-event: func(callback-id: u32, event: event-envelope) -> result<option<event-envelope>, plugin-error>;
    dispose: func(reason: close-reason) -> result<_, plugin-error>;
}

world plugin {
    import host;
    export guest;
}
"#,
                world: "plugin",
            });

            use self::cordis::plugin::host as wit_host;
            use self::cordis::plugin::types as wit_types;
            use self::exports::cordis::plugin::guest::Guest as WitGuest;

            struct WasmThreadBound<T>(T);
            // SAFETY: Cordis Wasm Component guests execute on single-threaded `wasm32`
            // linear memory without shared-memory threads (`atomics`).
            unsafe impl<T> Send for WasmThreadBound<T> {}
            // SAFETY: Same single-threaded `wasm32` invariant as `Send`.
            unsafe impl<T> Sync for WasmThreadBound<T> {}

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
                for c in [WireCodec::Rkyv, WireCodec::Postcard, WireCodec::Cbor, WireCodec::Json] {
                    if mask.contains(c) {
                        out.push(codec_to_wit(c));
                    }
                }
                out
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
                    AbiStatusCode::PolledAfterCompletion => wit_types::StatusCode::PolledAfterCompletion,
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
                    wit_types::StatusCode::PolledAfterCompletion => AbiStatusCode::PolledAfterCompletion,
                    wit_types::StatusCode::CodecChanged => AbiStatusCode::CodecChanged,
                }
            }

            fn error_to_wit(err: PluginError) -> wit_types::PluginError {
                let status = status_to_wit(err.status_code());
                wit_types::PluginError {
                    status,
                    code: err.code.unwrap_or_default(),
                    message: err.message,
                }
            }

            fn error_from_wit(err: wit_types::PluginError) -> PluginError {
                PluginError {
                    status: status_from_wit(err.status) as u32,
                    code: if err.code.is_empty() { None } else { Some(err.code) },
                    message: err.message,
                }
            }

            struct WitReg(WasmThreadBound<wit_host::Registration>);
            impl WasmRegistrationOps for WitReg {
                fn unregister(&self) -> PluginResult<()> {
                    self.0.0.unregister().map_err(error_from_wit)
                }
            }

            struct WitRealm(WasmThreadBound<wit_host::ServiceRealm>);
            impl WasmServiceRealmOps for WitRealm {
                fn as_any(&self) -> &dyn Any { self }
            }

            struct WitScope(WasmThreadBound<wit_host::Scope>);
            impl WasmScopeOps for WitScope {
                fn as_any(&self) -> &dyn Any { self }
            }

            struct WitTx(WasmThreadBound<wit_host::StreamTx>);
            impl WasmStreamTxOps for WitTx {
                fn send(&self, codec: WireCodec, payload: AbiBytes) -> PluginResult<()> {
                    self.0.0.send(codec_to_wit(codec), payload.as_slice()).map_err(error_from_wit)
                }
                fn close(&self) -> PluginResult<()> {
                    self.0.0.close().map_err(error_from_wit)
                }
            }

            struct WitRx(WasmThreadBound<wit_host::StreamRx>);
            impl WasmStreamRxOps for WitRx {
                fn recv(&self) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
                    self.0.0.recv()
                        .map(|opt| opt.map(|f| (codec_from_wit(f.codec), AbiBytes::from_slice(&f.payload))))
                        .map_err(error_from_wit)
                }
                fn grant(&self, credit: u32) -> PluginResult<()> {
                    self.0.0.grant(credit).map_err(error_from_wit)
                }
                fn close(&self) -> PluginResult<()> {
                    self.0.0.close().map_err(error_from_wit)
                }
            }

            struct WitCtx(WasmThreadBound<wit_host::Context>);
            impl WitCtx {
                fn into_resource(ctx: wit_host::Context) -> WasmContextResource {
                    WasmContextResource::new(Arc::new(Self(WasmThreadBound(ctx))))
                }
            }

            impl WasmHostOps for WitCtx {
                fn generation(&self) -> u64 { self.0.0.generation() }
                fn provide_service(&self, service_name: &str, fp: ContractFingerprint, codecs: CodecMask, cb_id: u32) -> PluginResult<WasmRegistrationResource> {
                    let c = codec_mask_to_wit(codecs);
                    let r = self.0.0.provide_service(service_name, fp.0, &c, cb_id).map_err(error_from_wit)?;
                    Ok(WasmRegistrationResource::new(WitReg(WasmThreadBound(r))))
                }
                fn negotiate_service_codec(&self, service_name: &str, fp: ContractFingerprint, preferred: &[WireCodec]) -> PluginResult<WireCodec> {
                    let c: Vec<_> = preferred.iter().copied().map(codec_to_wit).collect();
                    self.0.0.negotiate_service_codec(service_name, fp.0, &c).map(codec_from_wit).map_err(error_from_wit)
                }
                fn call_service(&self, service_name: &str, fp: ContractFingerprint, codec: WireCodec, method: &str, payload: AbiBytes) -> PluginResult<(WireCodec, AbiBytes)> {
                    let e = self.0.0.call_service(service_name, fp.0, codec_to_wit(codec), method, payload.as_slice()).map_err(error_from_wit)?;
                    Ok((codec_from_wit(e.codec), AbiBytes::from_slice(&e.payload)))
                }
                fn subscribe_event(&self, event_name: &str, role: WasmEventRole, codecs: CodecMask, cb_id: u32, flags: WasmListenerFlags) -> PluginResult<WasmRegistrationResource> {
                    let c = codec_mask_to_wit(codecs);
                    let r = match role {
                        WasmEventRole::Observer => wit_types::EventRole::Observer,
                        WasmEventRole::Responder => wit_types::EventRole::Responder,
                        WasmEventRole::Mapper => wit_types::EventRole::Mapper,
                        WasmEventRole::Around => wit_types::EventRole::Around,
                    };
                    let mut wf = wit_types::ListenerFlags::empty();
                    if flags.global { wf |= wit_types::ListenerFlags::GLOBAL; }
                    if flags.prepend { wf |= wit_types::ListenerFlags::PREPEND; }
                    if flags.once { wf |= wit_types::ListenerFlags::ONCE; }
                    let reg = self.0.0.subscribe_event(event_name, r, &c, cb_id, wf).map_err(error_from_wit)?;
                    Ok(WasmRegistrationResource::new(WitReg(WasmThreadBound(reg))))
                }
                fn emit_event(&self, event_name: &str, scoped: bool, codec: WireCodec, payload: AbiBytes, origin_tag: Option<u64>) -> PluginResult<()> {
                    self.0.0.emit_event(event_name, scoped, codec_to_wit(codec), payload.as_slice(), origin_tag).map_err(error_from_wit)
                }
                fn query_event(&self, event_name: &str, scoped: bool, codec: WireCodec, payload: AbiBytes, origin_tag: Option<u64>) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
                    self.0.0.query_event(event_name, scoped, codec_to_wit(codec), payload.as_slice(), origin_tag)
                        .map(|opt| opt.map(|e| (codec_from_wit(e.codec), AbiBytes::from_slice(&e.payload))))
                        .map_err(error_from_wit)
                }
                fn waterfall_event(&self, event_name: &str, scoped: bool, codec: WireCodec, payload: AbiBytes, origin_tag: Option<u64>) -> PluginResult<(WireCodec, AbiBytes)> {
                    let e = self.0.0.waterfall_event(event_name, scoped, codec_to_wit(codec), payload.as_slice(), origin_tag).map_err(error_from_wit)?;
                    Ok((codec_from_wit(e.codec), AbiBytes::from_slice(&e.payload)))
                }
                fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource> {
                    let r = wit_host::new_service_realm().map_err(error_from_wit)?;
                    Ok(WasmServiceRealmResource::new(WitRealm(WasmThreadBound(r))))
                }
                fn with_isolated_service(&self, service_name: &str) -> PluginResult<WasmContextResource> {
                    self.0.0.with_isolated_service(service_name).map(Self::into_resource).map_err(error_from_wit)
                }
                fn with_service_realms(&self, mappings: &[(&str, &WasmServiceRealmResource)]) -> PluginResult<WasmContextResource> {
                    let mut wit_m = Vec::with_capacity(mappings.len());
                    for (name, realm) in mappings {
                        let Some(wr) = realm.ops().as_any().downcast_ref::<WitRealm>() else {
                            return Err(PluginError::with_status(AbiStatusCode::InvalidArg, "non-WIT service realm"));
                        };
                        wit_m.push(wit_host::RealmMapping { service_name: (*name).to_owned(), realm: &wr.0.0 });
                    }
                    self.0.0.with_service_realms(&wit_m).map(Self::into_resource).map_err(error_from_wit)
                }
                fn scope(&self) -> PluginResult<WasmScopeResource> {
                    let s = self.0.0.scope().map_err(error_from_wit)?;
                    Ok(WasmScopeResource::new(WitScope(WasmThreadBound(s))))
                }
                fn with_child_scope(&self) -> PluginResult<WasmContextResource> {
                    self.0.0.with_child_scope().map(Self::into_resource).map_err(error_from_wit)
                }
                fn log(&self, level: WasmLogLevel, target: &str, message: &str) {
                    let l = match level {
                        WasmLogLevel::Error => wit_types::LogLevel::Error,
                        WasmLogLevel::Warn => wit_types::LogLevel::Warn,
                        WasmLogLevel::Info => wit_types::LogLevel::Info,
                        WasmLogLevel::Debug => wit_types::LogLevel::Debug,
                        WasmLogLevel::Trace => wit_types::LogLevel::Trace,
                    };
                    self.0.0.log(l, target, message);
                }
                fn caller_plugin_id(&self) -> Option<String> { self.0.0.caller_plugin_id() }
                fn caller_has_permission(&self, permission_id: &str) -> bool { self.0.0.caller_has_permission(permission_id) }
                fn container_dir(&self, kind: ContainerDirKind) -> PluginResult<String> {
                    let k = match kind {
                        ContainerDirKind::Data => wit_types::ContainerDirKind::Data,
                        ContainerDirKind::Cache => wit_types::ContainerDirKind::Cache,
                        ContainerDirKind::Tmp => wit_types::ContainerDirKind::Tmp,
                    };
                    self.0.0.container_dir(k).map_err(error_from_wit)
                }
                fn stream_open(&self, initial_credit: u32) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> {
                    let p = self.0.0.stream_open(initial_credit).map_err(error_from_wit)?;
                    Ok((
                        WasmStreamTxResource::new(WitTx(WasmThreadBound(p.tx))),
                        WasmStreamRxResource::new(WitRx(WasmThreadBound(p.rx))),
                    ))
                }
            }

            struct ComponentGuest;
            static GUEST: ::std::sync::OnceLock<
                $crate::entry::WasmGuestPlugin<__CordisWasmExportedPlugin>,
            > = ::std::sync::OnceLock::new();
            static ACTIVATED: ::std::sync::atomic::AtomicBool = ::std::sync::atomic::AtomicBool::new(false);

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
                    let already = ACTIVATED.swap(true, ::std::sync::atomic::Ordering::AcqRel);
                    let out = if already {
                        guest().rehydrate_with_codec(res, codec, Some(&config))
                    } else {
                        guest().init_with_codec(res, codec, &config)
                    };
                    out.map_err(error_to_wit)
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
                    let out = guest()
                        .invoke_event(callback_id, event.event_name.clone(), codec, payload)
                        .map_err(error_to_wit)?;
                    Ok(out.map(|(c, b)| wit_types::EventEnvelope {
                        codec: codec_to_wit(c),
                        event_name: event.event_name,
                        payload: b.as_slice().to_vec(),
                    }))
                }

                fn dispose(reason: wit_types::CloseReason) -> Result<(), wit_types::PluginError> {
                    ACTIVATED.store(false, ::std::sync::atomic::Ordering::Release);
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
