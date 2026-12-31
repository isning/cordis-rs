//! Forward invariant tests for Wasm guest lifecycle, WIT metadata,
//! rehydration, transferable stream cleanup, and caller isolation.
#![allow(missing_docs, dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_permissions_contract::ContainerDirKind;
use cordis_plugin_sdk::prelude::*;
use cordis_plugin_sdk::wasm_host::{
    WasmCloseReason, WasmContextResource, WasmEventRole, WasmHostOps, WasmListenerFlags,
    WasmRegistrationOps, WasmRegistrationResource, WasmScopeResource, WasmServiceRealmResource,
    WasmStreamRxOps, WasmStreamRxResource, WasmStreamTxOps, WasmStreamTxResource,
};
use cordis_plugin_sdk::{
    AbiBytes, AbiStatusCode, BoxFuture, CodecMask, ContractFingerprint, CordisPluginEntry,
    LogLevel, PluginConfig, PluginError, PluginResult, WasmGuestPlugin, WireCodec, decode_portable,
    encode_portable,
};

struct NoopReg;
impl WasmRegistrationOps for NoopReg {
    fn unregister(&self) -> PluginResult<()> {
        Ok(())
    }
}

struct MockTx(Arc<AtomicUsize>);
impl WasmStreamTxOps for MockTx {
    fn send(&self, _codec: WireCodec, _payload: AbiBytes) -> PluginResult<()> {
        Ok(())
    }
    fn close(&self) -> PluginResult<()> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

struct MockRx(Arc<AtomicUsize>);
impl WasmStreamRxOps for MockRx {
    fn recv(&self) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
        Ok(None)
    }
    fn grant(&self, _credit: u32) -> PluginResult<()> {
        Ok(())
    }
    fn close(&self) -> PluginResult<()> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

struct RehydrateHost {
    provided_cb_ids: Arc<parking_lot::Mutex<Vec<u32>>>,
    tx_closes: Arc<AtomicUsize>,
    rx_closes: Arc<AtomicUsize>,
}

impl WasmHostOps for RehydrateHost {
    fn generation(&self) -> u64 {
        1
    }
    fn provide_service(
        &self,
        _service_name: &str,
        _contract_fingerprint: Option<ContractFingerprint>,
        _codecs: CodecMask,
        callback_id: u32,
    ) -> PluginResult<WasmRegistrationResource> {
        self.provided_cb_ids.lock().push(callback_id);
        Ok(WasmRegistrationResource::new(NoopReg))
    }
    fn service_codec_mask(&self, _service_name: &str) -> PluginResult<CodecMask> {
        Ok(CodecMask::ALL)
    }
    fn call_service(
        &self,
        _service_name: &str,
        _contract_fingerprint: Option<ContractFingerprint>,
        codec: WireCodec,
        _method: &str,
        payload: AbiBytes,
    ) -> PluginResult<(WireCodec, AbiBytes)> {
        Ok((codec, payload))
    }
    fn subscribe_event(
        &self,
        _event_name: &str,
        _role: WasmEventRole,
        _codecs: CodecMask,
        _callback_id: u32,
        _flags: WasmListenerFlags,
    ) -> PluginResult<WasmRegistrationResource> {
        Ok(WasmRegistrationResource::new(NoopReg))
    }
    fn emit_event(
        &self,
        _event_name: &str,
        _target_scope: Option<&WasmScopeResource>,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin_tag: Option<u64>,
    ) -> PluginResult<()> {
        Ok(())
    }
    fn query_event(
        &self,
        _event_name: &str,
        _target_scope: Option<&WasmScopeResource>,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin_tag: Option<u64>,
    ) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
        Ok(None)
    }
    fn waterfall_event(
        &self,
        _event_name: &str,
        _target_scope: Option<&WasmScopeResource>,
        codec: WireCodec,
        payload: AbiBytes,
        _origin_tag: Option<u64>,
    ) -> PluginResult<(WireCodec, AbiBytes)> {
        Ok((codec, payload))
    }
    fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource> {
        Err(PluginError::new("unused"))
    }
    fn with_isolated_service(&self, _service_name: &str) -> PluginResult<WasmContextResource> {
        Err(PluginError::new("unused"))
    }
    fn with_service_realms(
        &self,
        _mappings: &[(&str, &WasmServiceRealmResource)],
    ) -> PluginResult<WasmContextResource> {
        Err(PluginError::new("unused"))
    }
    fn scope(&self) -> PluginResult<WasmScopeResource> {
        Err(PluginError::new("unused"))
    }
    fn with_child_scope(&self) -> PluginResult<WasmContextResource> {
        Err(PluginError::new("unused"))
    }
    fn log(&self, _level: LogLevel, _target: &str, _message: &str) {}
    fn caller_plugin_id(&self) -> Option<String> {
        None
    }
    fn caller_has_permission(&self, _permission_id: &str) -> bool {
        false
    }
    fn container_dir(&self, _kind: ContainerDirKind) -> PluginResult<String> {
        Err(PluginError::new("unused"))
    }
    fn stream_open(
        &self,
        _initial_credit: u32,
    ) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> {
        Ok((
            WasmStreamTxResource::new(MockTx(Arc::clone(&self.tx_closes))),
            WasmStreamRxResource::new(MockRx(Arc::clone(&self.rx_closes))),
        ))
    }
}

static REHYDRATE_CLEANUPS: AtomicUsize = AtomicUsize::new(0);

struct RehydratePlugin;
impl CordisPluginEntry for RehydratePlugin {
    type Config = ();
    const NAME: &'static str = "test.rehydrate";
    const VERSION: &'static str = "0.1.0";

    fn apply(ctx: Context, _config: ()) -> BoxFuture<'static, PluginResult> {
        Box::pin(async move {
            let handle = ctx.provide_dynamic_portable(
                "rehydrate.svc",
                CodecMask::ALL,
                |m, c, p| async move {
                    assert_eq!(m, "ping");
                    let v: i64 = decode_portable(c, &p)?;
                    encode_portable(c, &(v + 1))
                },
            )?;
            ctx.effect_sync(move || {
                REHYDRATE_CLEANUPS.fetch_add(1, Ordering::AcqRel);
                drop(handle);
            })?;
            Ok(())
        })
    }
}

#[test]
fn wasm_guest_rehydrate_rebuilds_callback_tables_and_streams_auto_close() {
    REHYDRATE_CLEANUPS.store(0, Ordering::Release);
    assert!(
        cordis_plugin_sdk::wit_guest::CORDIS_PLUGIN_WIT.contains("package cordis:plugin@0.4.0;")
    );
    assert!(cordis_plugin_sdk::wit_guest::CORDIS_PLUGIN_WIT.contains("world plugin"));
    assert!(!cordis_plugin_sdk::wit_guest::CORDIS_PLUGIN_WIT.contains("around,"));

    let provided_cb_ids = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let tx_closes = Arc::new(AtomicUsize::new(0));
    let rx_closes = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(RehydrateHost {
        provided_cb_ids: Arc::clone(&provided_cb_ids),
        tx_closes: Arc::clone(&tx_closes),
        rx_closes: Arc::clone(&rx_closes),
    });

    // Idempotent close + Drop auto-close
    {
        let (tx, rx) = host.stream_open(8).expect("open");
        tx.close().expect("close tx 1");
        tx.close().expect("close tx 2");
        drop(rx);
    }
    assert_eq!(tx_closes.load(Ordering::Acquire), 1);
    assert_eq!(rx_closes.load(Ordering::Acquire), 1);

    // WasmGuestPlugin init -> rehydrate rebuilds callback table deterministically
    let guest = WasmGuestPlugin::<RehydratePlugin>::new();
    let res1 = WasmContextResource::new(Arc::clone(&host) as Arc<dyn WasmHostOps>);
    guest.init(res1, WireCodec::Json, b"").expect("init");
    assert_eq!(
        guest
            .init(
                WasmContextResource::new(Arc::clone(&host) as Arc<dyn WasmHostOps>),
                WireCodec::Json,
                b"",
            )
            .expect_err("second init on active guest must fail")
            .status_code(),
        AbiStatusCode::InvalidArg
    );
    let cb1 = *provided_cb_ids.lock().last().expect("cb1");

    let req = encode_portable(WireCodec::Json, &41i64).expect("encode");
    let resp = guest
        .invoke_service(cb1, "ping".to_owned(), WireCodec::Json, req.clone())
        .expect("invoke 1");
    let out1: i64 = decode_portable(WireCodec::Json, &resp).expect("decode 1");
    assert_eq!(out1, 42);

    let res2 = WasmContextResource::new(Arc::clone(&host) as Arc<dyn WasmHostOps>);
    guest
        .rehydrate(res2, WireCodec::Json, b"")
        .expect("rehydrate");
    assert_eq!(REHYDRATE_CLEANUPS.load(Ordering::Acquire), 1);
    let cb2 = *provided_cb_ids.lock().last().expect("cb2");
    assert_eq!(cb2, cb1, "rehydrate must assign deterministic callback IDs");

    let resp2 = guest
        .invoke_service(cb2, "ping".to_owned(), WireCodec::Json, req)
        .expect("invoke 2");
    let out2: i64 = decode_portable(WireCodec::Json, &resp2).expect("decode 2");
    assert_eq!(out2, 42);

    guest.dispose(WasmCloseReason::Dispose).expect("dispose");
    assert_eq!(REHYDRATE_CLEANUPS.load(Ordering::Acquire), 2);
    assert_eq!(
        guest
            .rehydrate(
                WasmContextResource::new(Arc::clone(&host) as Arc<dyn WasmHostOps>),
                WireCodec::Json,
                b"",
            )
            .expect_err("rehydrate after dispose must fail")
            .status_code(),
        AbiStatusCode::Unavailable
    );
}

#[path = "wasm_guest_runtime_parts/stream_return_cleanup.rs"]
mod stream_return_cleanup;

#[cordis_service(name = "wasm.guarded", portable)]
trait WasmGuardedSvc {
    async fn secret(&self) -> PluginResult<u32>;
}

struct WasmGuardedSvcImpl;
impl WasmGuardedSvc for WasmGuardedSvcImpl {
    #[cordis_require_permission("wasm:secret")]
    async fn secret(&self) -> PluginResult<u32> {
        Ok(99)
    }
}

struct CallerHost {
    allow: bool,
}

impl WasmHostOps for CallerHost {
    fn generation(&self) -> u64 {
        1
    }
    fn provide_service(
        &self,
        _: &str,
        _: Option<ContractFingerprint>,
        _: CodecMask,
        _: u32,
    ) -> PluginResult<WasmRegistrationResource> {
        Ok(WasmRegistrationResource::new(NoopReg))
    }
    fn service_codec_mask(&self, _: &str) -> PluginResult<CodecMask> {
        Ok(CodecMask::ALL)
    }
    fn call_service(
        &self,
        _: &str,
        _: Option<ContractFingerprint>,
        c: WireCodec,
        _: &str,
        p: AbiBytes,
    ) -> PluginResult<(WireCodec, AbiBytes)> {
        Ok((c, p))
    }
    fn subscribe_event(
        &self,
        _: &str,
        _: WasmEventRole,
        _: CodecMask,
        _: u32,
        _: WasmListenerFlags,
    ) -> PluginResult<WasmRegistrationResource> {
        Ok(WasmRegistrationResource::new(NoopReg))
    }
    fn emit_event(
        &self,
        _: &str,
        _: Option<&WasmScopeResource>,
        _: WireCodec,
        _: AbiBytes,
        _: Option<u64>,
    ) -> PluginResult<()> {
        Ok(())
    }
    fn query_event(
        &self,
        _: &str,
        _: Option<&WasmScopeResource>,
        _: WireCodec,
        _: AbiBytes,
        _: Option<u64>,
    ) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
        Ok(None)
    }
    fn waterfall_event(
        &self,
        _: &str,
        _: Option<&WasmScopeResource>,
        c: WireCodec,
        p: AbiBytes,
        _: Option<u64>,
    ) -> PluginResult<(WireCodec, AbiBytes)> {
        Ok((c, p))
    }
    fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource> {
        Err(PluginError::new("unused"))
    }
    fn with_isolated_service(&self, _: &str) -> PluginResult<WasmContextResource> {
        Err(PluginError::new("unused"))
    }
    fn with_service_realms(
        &self,
        _: &[(&str, &WasmServiceRealmResource)],
    ) -> PluginResult<WasmContextResource> {
        Err(PluginError::new("unused"))
    }
    fn scope(&self) -> PluginResult<WasmScopeResource> {
        Err(PluginError::new("unused"))
    }
    fn with_child_scope(&self) -> PluginResult<WasmContextResource> {
        Err(PluginError::new("unused"))
    }
    fn log(&self, _: LogLevel, _: &str, _: &str) {}
    fn caller_plugin_id(&self) -> Option<String> {
        Some("caller.plugin".to_owned())
    }
    fn caller_has_permission(&self, permission_id: &str) -> bool {
        self.allow && permission_id == "wasm:secret"
    }
    fn container_dir(&self, _: ContainerDirKind) -> PluginResult<String> {
        Err(PluginError::new("unused"))
    }
    fn stream_open(&self, _: u32) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> {
        Err(PluginError::new("unused"))
    }
}

#[tokio::test]
async fn portable_service_require_permission_does_not_recurse_and_enforces_caller_check() {
    use cordis_plugin_sdk::PortableDispatch;

    let svc = WasmGuardedSvcService::new(WasmGuardedSvcImpl);
    let req = encode_portable(WireCodec::Json, &()).expect("encode");

    let allow_ctx = Context::from_wasm(
        WasmContextResource::new(Arc::new(CallerHost { allow: true })),
        Arc::new(cordis_plugin_sdk::WasmPluginRuntime::new()),
    );
    let ok_bytes = svc
        .dispatch_portable_with_ctx(
            Some(&allow_ctx),
            "secret".to_owned(),
            WireCodec::Json,
            req.clone(),
        )
        .await
        .expect("permitted caller must succeed without stack overflow");
    let ok_val: cordis_plugin_sdk::WireResult<u32> =
        decode_portable(WireCodec::Json, &ok_bytes).expect("decode");
    match ok_val {
        cordis_plugin_sdk::WireResult::Ok(v) => assert_eq!(v, 99),
        cordis_plugin_sdk::WireResult::Err(e) => panic!("unexpected err: {e:?}"),
    }

    let deny_ctx = Context::from_wasm(
        WasmContextResource::new(Arc::new(CallerHost { allow: false })),
        Arc::new(cordis_plugin_sdk::WasmPluginRuntime::new()),
    );
    let deny_bytes = svc
        .dispatch_portable_with_ctx(Some(&deny_ctx), "secret".to_owned(), WireCodec::Json, req)
        .await
        .expect("dispatch returns WireResult::Err");
    match decode_portable::<cordis_plugin_sdk::WireResult<u32>>(WireCodec::Json, &deny_bytes)
        .expect("decode err")
    {
        cordis_plugin_sdk::WireResult::Err(denied) => {
            assert_eq!(denied.status_code(), AbiStatusCode::PermissionDenied);
        }
        cordis_plugin_sdk::WireResult::Ok(v) => panic!("unpermitted caller succeeded with {v}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn nested_unattributed_wasm_call_clears_outer_tls_and_dynamic_service_enforces_codecs_and_caller()
 {
    use cordis_plugin_sdk::PortableDispatch;

    struct StaticAllowAll;
    impl cordis_plugin_sdk::permissions::CallerPermissionCheck for StaticAllowAll {
        fn has_permission(&self, _caller: &str, _perm: &str) -> bool {
            true
        }
    }

    struct UnattributedWasmHost;
    impl WasmHostOps for UnattributedWasmHost {
        fn generation(&self) -> u64 {
            1
        }
        fn provide_service(
            &self,
            _: &str,
            _: Option<ContractFingerprint>,
            _: CodecMask,
            _: u32,
        ) -> PluginResult<WasmRegistrationResource> {
            Ok(WasmRegistrationResource::new(NoopReg))
        }
        fn service_codec_mask(&self, _: &str) -> PluginResult<CodecMask> {
            Ok(CodecMask::ALL)
        }
        fn call_service(
            &self,
            _: &str,
            _: Option<ContractFingerprint>,
            c: WireCodec,
            _: &str,
            p: AbiBytes,
        ) -> PluginResult<(WireCodec, AbiBytes)> {
            Ok((c, p))
        }
        fn subscribe_event(
            &self,
            ev: &str,
            _: WasmEventRole,
            _: CodecMask,
            _: u32,
            _: WasmListenerFlags,
        ) -> PluginResult<WasmRegistrationResource> {
            struct FailReg;
            impl WasmRegistrationOps for FailReg {
                fn unregister(&self) -> PluginResult<()> {
                    Err(PluginError::new("unreg-failed"))
                }
            }
            if ev == "wasm.unreg.fail" {
                Ok(WasmRegistrationResource::new(FailReg))
            } else {
                Ok(WasmRegistrationResource::new(NoopReg))
            }
        }
        fn emit_event(
            &self,
            _: &str,
            _: Option<&WasmScopeResource>,
            _: WireCodec,
            _: AbiBytes,
            _: Option<u64>,
        ) -> PluginResult<()> {
            Ok(())
        }
        fn query_event(
            &self,
            _: &str,
            _: Option<&WasmScopeResource>,
            _: WireCodec,
            _: AbiBytes,
            _: Option<u64>,
        ) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
            Ok(None)
        }
        fn waterfall_event(
            &self,
            _: &str,
            _: Option<&WasmScopeResource>,
            c: WireCodec,
            p: AbiBytes,
            _: Option<u64>,
        ) -> PluginResult<(WireCodec, AbiBytes)> {
            Ok((c, p))
        }
        fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource> {
            Err(PluginError::new("unused"))
        }
        fn with_isolated_service(&self, _: &str) -> PluginResult<WasmContextResource> {
            Err(PluginError::new("unused"))
        }
        fn with_service_realms(
            &self,
            _: &[(&str, &WasmServiceRealmResource)],
        ) -> PluginResult<WasmContextResource> {
            Err(PluginError::new("unused"))
        }
        fn scope(&self) -> PluginResult<WasmScopeResource> {
            Err(PluginError::new("unused"))
        }
        fn with_child_scope(&self) -> PluginResult<WasmContextResource> {
            Err(PluginError::new("unused"))
        }
        fn log(&self, _: LogLevel, _: &str, _: &str) {}
        fn caller_plugin_id(&self) -> Option<String> {
            None
        }
        fn caller_has_permission(&self, _: &str) -> bool {
            false
        }
        fn container_dir(&self, _: ContainerDirKind) -> PluginResult<String> {
            Err(PluginError::new("unused"))
        }
        fn stream_open(
            &self,
            _: u32,
        ) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> {
            Err(PluginError::new("unused"))
        }
    }

    let svc = WasmGuardedSvcService::new(WasmGuardedSvcImpl);
    let req = encode_portable(WireCodec::Json, &()).expect("encode");
    let anon_wasm_ctx = Context::from_wasm(
        WasmContextResource::new(Arc::new(UnattributedWasmHost)),
        Arc::new(cordis_plugin_sdk::WasmPluginRuntime::new()),
    );

    // Even when an outer privileged Static caller is active in TLS, an
    // unattributed Wasm service call must fail closed (PermissionDenied).
    let outer_caller = cordis_plugin_sdk::permissions::CallerContext {
        plugin_id: "outer.privileged".to_owned(),
        checker: Arc::new(StaticAllowAll),
    };
    let resp = cordis_plugin_sdk::permissions::with_caller_context(
        outer_caller,
        svc.dispatch_portable_with_ctx(
            Some(&anon_wasm_ctx),
            "secret".to_owned(),
            WireCodec::Json,
            req.clone(),
        ),
    )
    .await
    .expect("dispatch returns WireResult::Err");
    match decode_portable::<cordis_plugin_sdk::WireResult<u32>>(WireCodec::Json, &resp)
        .expect("decode")
    {
        cordis_plugin_sdk::WireResult::Err(err) => {
            assert_eq!(err.status_code(), AbiStatusCode::PermissionDenied);
        }
        cordis_plugin_sdk::WireResult::Ok(v) => {
            panic!("unattributed nested Wasm call leaked outer TLS and returned {v}");
        }
    }

    // Dynamic portable service on Wasm enforces codec_mask and binds caller TLS.
    let rt = Arc::new(cordis_plugin_sdk::WasmPluginRuntime::new());
    let dyn_ctx = Context::from_wasm(
        WasmContextResource::new(Arc::new(CallerHost { allow: true })),
        Arc::clone(&rt),
    );
    let _dyn_handle = dyn_ctx
        .provide_dynamic_portable(
            "dyn.guarded",
            CodecMask::from_codec(WireCodec::Json),
            |_m, c, _p| async move {
                cordis_plugin_sdk::permissions::ensure_caller_has_permission("wasm:secret")?;
                encode_portable(c, &7u32)
            },
        )
        .expect("provide_dynamic_portable");

    // Disallowed codec must be rejected with CodecUnsupported.
    let bad_codec_err = rt
        .invoke_service(1, "ping".to_owned(), WireCodec::Cbor, AbiBytes::empty())
        .expect_err("CBOR must be rejected when only JSON is allowed");
    assert_eq!(bad_codec_err.status_code(), AbiStatusCode::CodecUnsupported);

    // Allowed codec with permitted caller must succeed.
    let ok_dyn = rt
        .invoke_service(1, "ping".to_owned(), WireCodec::Json, req)
        .expect("JSON dynamic call with permitted caller must succeed");
    let v: u32 = decode_portable(WireCodec::Json, &ok_dyn).expect("decode");
    assert_eq!(v, 7);

    // Wasm contexts reject native-only around and wire-prefix registrations fail-closed.
    assert!(
        dyn_ctx
            .on_portable_around::<u32, _, _>(
                "wasm.around.ev",
                CodecMask::ALL,
                cordis_plugin_sdk::ListenerOptions::default(),
                |x, _n| async move { Ok(x) },
            )
            .is_err()
    );
    assert!(
        dyn_ctx
            .on_wire_prefix("wasm.pfx.", CodecMask::ALL, |_ev, _cod, _b, _orig| async {
                Ok(())
            })
            .is_err()
    );

    let wasm_client = anon_wasm_ctx
        .service::<WasmGuardedSvcService>()
        .expect("wasm portable proxy");
    let _ = wasm_client.secret().await;
    let _ = anon_wasm_ctx
        .call_dynamic_portable("dyn.wasm", "m", WireCodec::Json, AbiBytes::empty())
        .await;
    assert_eq!(
        anon_wasm_ctx.portable_service_codec_mask("dyn.wasm"),
        CodecMask::ALL
    );
    assert_eq!(
        anon_wasm_ctx.event_wire_codec_mask("ev.wasm"),
        CodecMask::ALL
    );
    let fail_sub = anon_wasm_ctx
        .on_portable::<u32, _, _>("wasm.unreg.fail", CodecMask::ALL, |_| async { Ok(()) })
        .expect("register wasm observer");
    assert!(fail_sub.unsubscribe().is_err());
    let r_un = cordis_plugin_sdk::Routing::Unscoped;
    let b1 = AbiBytes::from_slice(b"1");
    anon_wasm_ctx
        .emit_wire_raw("ev.w", r_un.clone(), WireCodec::Json, b1.clone(), None)
        .await
        .unwrap();
    let _ = anon_wasm_ctx
        .query_wire_raw("ev.w", r_un.clone(), WireCodec::Json, b1.clone(), None)
        .await
        .unwrap();
    let _ = anon_wasm_ctx
        .waterfall_wire_raw("ev.w", r_un.clone(), WireCodec::Json, b1, None)
        .await
        .unwrap();
    assert!(
        anon_wasm_ctx
            .emit_portable("ev.w", r_un.clone(), &1u32, CodecMask::EMPTY)
            .await
            .is_err()
    );
    assert!(
        anon_wasm_ctx
            .query_portable::<u32, u32>("ev.w", r_un.clone(), &1u32, CodecMask::EMPTY)
            .await
            .is_err()
    );
    assert!(
        anon_wasm_ctx
            .waterfall_portable("ev.w", r_un, &1u32, CodecMask::EMPTY)
            .await
            .is_err()
    );
}
