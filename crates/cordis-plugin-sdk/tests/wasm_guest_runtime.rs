//! Forward invariant tests for Wasm guest lifecycle, WIT metadata,
//! rehydration, transferable stream cleanup, and caller isolation.
#![allow(missing_docs, dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_permissions_contract::ContainerDirKind;
use cordis_plugin_sdk::prelude::*;
use cordis_plugin_sdk::wasm_host::{
    WasmCloseReason, WasmContextResource, WasmEventRole, WasmHostOps, WasmListenerFlags,
    WasmLogLevel, WasmRegistrationOps, WasmRegistrationResource, WasmScopeResource,
    WasmServiceRealmResource, WasmStreamRxOps, WasmStreamRxResource, WasmStreamTxOps,
    WasmStreamTxResource,
};
use cordis_plugin_sdk::{
    AbiBytes, AbiStatusCode, BoxFuture, CodecMask, ContractFingerprint, CordisPluginEntry,
    PluginConfig, PluginError, PluginResult, WasmGuestPlugin, WireCodec, decode_portable,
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
        _contract_fingerprint: ContractFingerprint,
        _codecs: CodecMask,
        callback_id: u32,
    ) -> PluginResult<WasmRegistrationResource> {
        self.provided_cb_ids.lock().push(callback_id);
        Ok(WasmRegistrationResource::new(NoopReg))
    }
    fn negotiate_service_codec(
        &self,
        _service_name: &str,
        _contract_fingerprint: ContractFingerprint,
        _preferred_codecs: &[WireCodec],
    ) -> PluginResult<WireCodec> {
        Ok(WireCodec::Json)
    }
    fn call_service(
        &self,
        _service_name: &str,
        _contract_fingerprint: ContractFingerprint,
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
        _scoped: bool,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin_tag: Option<u64>,
    ) -> PluginResult<()> {
        Ok(())
    }
    fn query_event(
        &self,
        _event_name: &str,
        _scoped: bool,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin_tag: Option<u64>,
    ) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
        Ok(None)
    }
    fn waterfall_event(
        &self,
        _event_name: &str,
        _scoped: bool,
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
    fn log(&self, _level: WasmLogLevel, _target: &str, _message: &str) {}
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

struct RehydratePlugin;
impl CordisPluginEntry for RehydratePlugin {
    type Config = ();
    const NAME: &'static str = "test.rehydrate";
    const VERSION: &'static str = "0.1.0";

    fn apply(ctx: Context, _config: ()) -> BoxFuture<'static, PluginResult> {
        Box::pin(async move {
            let _h = ctx.provide_dynamic_portable(
                "rehydrate.svc",
                CodecMask::ALL,
                |m, c, p| async move {
                    assert_eq!(m, "ping");
                    let v: i64 = decode_portable(c, &p)?;
                    encode_portable(c, &(v + 1))
                },
            )?;
            std::mem::forget(_h);
            Ok(())
        })
    }
}

#[test]
fn wasm_guest_rehydrate_rebuilds_callback_tables_and_streams_auto_close() {
    assert!(cordis_plugin_sdk::wit_guest::CORDIS_PLUGIN_WIT.contains("package cordis:plugin@0.3.0;"));
    assert!(cordis_plugin_sdk::wit_guest::CORDIS_PLUGIN_WIT.contains("world plugin"));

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
    guest.init(res1, b"").expect("init");
    let cb1 = *provided_cb_ids.lock().last().expect("cb1");

    let req = encode_portable(WireCodec::Json, &41i64).expect("encode");
    let resp = guest
        .invoke_service(cb1, "ping".to_owned(), WireCodec::Json, req.clone())
        .expect("invoke 1");
    let out1: i64 = decode_portable(WireCodec::Json, &resp).expect("decode 1");
    assert_eq!(out1, 42);

    let res2 = WasmContextResource::new(Arc::clone(&host) as Arc<dyn WasmHostOps>);
    guest.rehydrate(res2, None).expect("rehydrate");
    let cb2 = *provided_cb_ids.lock().last().expect("cb2");
    assert_eq!(cb2, cb1, "rehydrate must assign deterministic callback IDs");

    let resp2 = guest
        .invoke_service(cb2, "ping".to_owned(), WireCodec::Json, req)
        .expect("invoke 2");
    let out2: i64 = decode_portable(WireCodec::Json, &resp2).expect("decode 2");
    assert_eq!(out2, 42);

    let disposed = Arc::new(AtomicBool::new(false));
    assert!(!disposed.load(Ordering::Relaxed));
    guest.dispose(WasmCloseReason::Dispose).expect("dispose");
}

#[derive(PluginConfig, serde::Serialize, serde::Deserialize)]
struct CodecCfg {
    label: String,
}

struct CodecCfgPlugin;
impl CordisPluginEntry for CodecCfgPlugin {
    type Config = CodecCfg;
    const NAME: &'static str = "test.codec_cfg";
    const VERSION: &'static str = "0.1.0";

    fn apply(_ctx: Context, cfg: CodecCfg) -> BoxFuture<'static, PluginResult> {
        Box::pin(async move {
            assert!(!cfg.label.is_empty());
            Ok(())
        })
    }
}

#[test]
fn wasm_guest_init_with_codec_supports_cbor_postcard_and_rejects_rkyv() {
    let guest = WasmGuestPlugin::<CodecCfgPlugin>::new();
    let cfg = CodecCfg {
        label: "cbor-cfg".to_owned(),
    };

    let mut cbor_buf = Vec::new();
    ciborium::ser::into_writer(&cfg, &mut cbor_buf).expect("cbor encode");
    let host1 = Arc::new(RehydrateHost {
        provided_cb_ids: Arc::new(parking_lot::Mutex::new(Vec::new())),
        tx_closes: Arc::new(AtomicUsize::new(0)),
        rx_closes: Arc::new(AtomicUsize::new(0)),
    });
    guest
        .init_with_codec(WasmContextResource::new(host1), WireCodec::Cbor, &cbor_buf)
        .expect("CBOR config init");

    let postcard_buf = postcard::to_allocvec(&CodecCfg {
        label: "postcard-cfg".to_owned(),
    })
    .expect("postcard encode");
    let host2 = Arc::new(RehydrateHost {
        provided_cb_ids: Arc::new(parking_lot::Mutex::new(Vec::new())),
        tx_closes: Arc::new(AtomicUsize::new(0)),
        rx_closes: Arc::new(AtomicUsize::new(0)),
    });
    guest
        .rehydrate_with_codec(
            WasmContextResource::new(host2),
            WireCodec::Postcard,
            Some(&postcard_buf),
        )
        .expect("Postcard config rehydrate");

    let host3 = Arc::new(RehydrateHost {
        provided_cb_ids: Arc::new(parking_lot::Mutex::new(Vec::new())),
        tx_closes: Arc::new(AtomicUsize::new(0)),
        rx_closes: Arc::new(AtomicUsize::new(0)),
    });
    let rkyv_err = guest
        .init_with_codec(WasmContextResource::new(host3), WireCodec::Rkyv, b"raw")
        .expect_err("rkyv config must be rejected");
    assert_eq!(rkyv_err.status_code(), AbiStatusCode::CodecUnsupported);
}

#[test]
fn stream_return_encoder_closes_wasm_rx_on_encode_failure_even_without_ctx() {
    use cordis_plugin_sdk::portable_codec::PortableReturnEncoder;

    struct RawHandleMockRx {
        closes: Arc<AtomicUsize>,
    }
    impl WasmStreamRxOps for RawHandleMockRx {
        fn recv(&self) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
            Ok(None)
        }
        fn grant(&self, _credit: u32) -> PluginResult<()> {
            Ok(())
        }
        fn close(&self) -> PluginResult<()> {
            self.closes.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn raw_handle(&self) -> Option<u64> {
            Some(999)
        }
    }

    struct FailingMeta;
    impl serde::Serialize for FailingMeta {
        fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom(
                "intentional meta serialize failure",
            ))
        }
    }
    impl<'a> rkyv::Serialize<cordis_plugin_sdk::portable_codec::PortableRkyvSerializer<'a>>
        for FailingMeta
    {
        fn serialize(
            &self,
            _serializer: &mut cordis_plugin_sdk::portable_codec::PortableRkyvSerializer<'a>,
        ) -> Result<Self::Resolver, rkyv::rancor::Error> {
            Ok(())
        }
    }
    impl rkyv::Archive for FailingMeta {
        type Archived = ();
        type Resolver = ();
        fn resolve(&self, _resolver: Self::Resolver, _out: rkyv::Place<Self::Archived>) {}
    }

    struct RawStreamHost {
        tx_closes: Arc<AtomicUsize>,
        rx_closes: Arc<AtomicUsize>,
    }
    impl WasmHostOps for RawStreamHost {
        fn generation(&self) -> u64 { 1 }
        fn provide_service(&self, _: &str, _: ContractFingerprint, _: CodecMask, _: u32) -> PluginResult<WasmRegistrationResource> { Ok(WasmRegistrationResource::new(NoopReg)) }
        fn negotiate_service_codec(&self, _: &str, _: ContractFingerprint, _: &[WireCodec]) -> PluginResult<WireCodec> { Ok(WireCodec::Json) }
        fn call_service(&self, _: &str, _: ContractFingerprint, c: WireCodec, _: &str, p: AbiBytes) -> PluginResult<(WireCodec, AbiBytes)> { Ok((c, p)) }
        fn subscribe_event(&self, _: &str, _: WasmEventRole, _: CodecMask, _: u32, _: WasmListenerFlags) -> PluginResult<WasmRegistrationResource> { Ok(WasmRegistrationResource::new(NoopReg)) }
        fn emit_event(&self, _: &str, _: bool, _: WireCodec, _: AbiBytes, _: Option<u64>) -> PluginResult<()> { Ok(()) }
        fn query_event(&self, _: &str, _: bool, _: WireCodec, _: AbiBytes, _: Option<u64>) -> PluginResult<Option<(WireCodec, AbiBytes)>> { Ok(None) }
        fn waterfall_event(&self, _: &str, _: bool, c: WireCodec, p: AbiBytes, _: Option<u64>) -> PluginResult<(WireCodec, AbiBytes)> { Ok((c, p)) }
        fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource> { Err(PluginError::new("unused")) }
        fn with_isolated_service(&self, _: &str) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
        fn with_service_realms(&self, _: &[(&str, &WasmServiceRealmResource)]) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
        fn scope(&self) -> PluginResult<WasmScopeResource> { Err(PluginError::new("unused")) }
        fn with_child_scope(&self) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
        fn log(&self, _: WasmLogLevel, _: &str, _: &str) {}
        fn caller_plugin_id(&self) -> Option<String> { None }
        fn caller_has_permission(&self, _: &str) -> bool { false }
        fn container_dir(&self, _: ContainerDirKind) -> PluginResult<String> { Err(PluginError::new("unused")) }
        fn stream_open(&self, _: u32) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> {
            Ok((
                WasmStreamTxResource::new(MockTx(Arc::clone(&self.tx_closes))),
                WasmStreamRxResource::new(RawHandleMockRx {
                    closes: Arc::clone(&self.rx_closes),
                }),
            ))
        }
    }

    let closes = Arc::new(AtomicUsize::new(0));
    let wasm_ctx = Context::from_wasm(
        WasmContextResource::new(Arc::new(RawStreamHost {
            tx_closes: Arc::new(AtomicUsize::new(0)),
            rx_closes: Arc::clone(&closes),
        })),
        Arc::new(cordis_plugin_sdk::WasmPluginRuntime::new()),
    );
    let (_tx, rx) = wasm_ctx
        .open_stream::<u32>(std::num::NonZeroU32::new(4).unwrap())
        .expect("open stream");

    let enc = PortableReturnEncoder::<(FailingMeta, cordis_plugin_sdk::CordisStreamRx<u32>)>::new();
    let err = enc
        .encode_return(None, WireCodec::Json, Ok((FailingMeta, rx)))
        .expect_err("meta serialize failure must propagate");
    assert_eq!(err.status_code(), AbiStatusCode::InvalidArg);
    assert_eq!(
        closes.load(Ordering::Acquire),
        1,
        "stream receiver must be closed exactly once on encode failure even when ctx is None"
    );
}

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
    fn generation(&self) -> u64 { 1 }
    fn provide_service(&self, _: &str, _: ContractFingerprint, _: CodecMask, _: u32) -> PluginResult<WasmRegistrationResource> {
        Ok(WasmRegistrationResource::new(NoopReg))
    }
    fn negotiate_service_codec(&self, _: &str, _: ContractFingerprint, _: &[WireCodec]) -> PluginResult<WireCodec> {
        Ok(WireCodec::Json)
    }
    fn call_service(&self, _: &str, _: ContractFingerprint, c: WireCodec, _: &str, p: AbiBytes) -> PluginResult<(WireCodec, AbiBytes)> {
        Ok((c, p))
    }
    fn subscribe_event(&self, _: &str, _: WasmEventRole, _: CodecMask, _: u32, _: WasmListenerFlags) -> PluginResult<WasmRegistrationResource> {
        Ok(WasmRegistrationResource::new(NoopReg))
    }
    fn emit_event(&self, _: &str, _: bool, _: WireCodec, _: AbiBytes, _: Option<u64>) -> PluginResult<()> { Ok(()) }
    fn query_event(&self, _: &str, _: bool, _: WireCodec, _: AbiBytes, _: Option<u64>) -> PluginResult<Option<(WireCodec, AbiBytes)>> { Ok(None) }
    fn waterfall_event(&self, _: &str, _: bool, c: WireCodec, p: AbiBytes, _: Option<u64>) -> PluginResult<(WireCodec, AbiBytes)> { Ok((c, p)) }
    fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource> { Err(PluginError::new("unused")) }
    fn with_isolated_service(&self, _: &str) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
    fn with_service_realms(&self, _: &[(&str, &WasmServiceRealmResource)]) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
    fn scope(&self) -> PluginResult<WasmScopeResource> { Err(PluginError::new("unused")) }
    fn with_child_scope(&self) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
    fn log(&self, _: WasmLogLevel, _: &str, _: &str) {}
    fn caller_plugin_id(&self) -> Option<String> { Some("caller.plugin".to_owned()) }
    fn caller_has_permission(&self, permission_id: &str) -> bool {
        self.allow && permission_id == "wasm:secret"
    }
    fn container_dir(&self, _: ContainerDirKind) -> PluginResult<String> { Err(PluginError::new("unused")) }
    fn stream_open(&self, _: u32) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> { Err(PluginError::new("unused")) }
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
        .dispatch_portable_with_ctx(Some(&allow_ctx), "secret".to_owned(), WireCodec::Json, req.clone())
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
async fn nested_unattributed_wasm_call_clears_outer_tls_and_dynamic_service_enforces_codecs_and_caller() {
    use cordis_plugin_sdk::PortableDispatch;

    struct StaticAllowAll;
    impl cordis_plugin_sdk::permissions::CallerPermissionCheck for StaticAllowAll {
        fn has_permission(&self, _caller: &str, _perm: &str) -> bool {
            true
        }
    }

    struct UnattributedWasmHost;
    impl WasmHostOps for UnattributedWasmHost {
        fn generation(&self) -> u64 { 1 }
        fn provide_service(&self, _: &str, _: ContractFingerprint, _: CodecMask, _: u32) -> PluginResult<WasmRegistrationResource> { Ok(WasmRegistrationResource::new(NoopReg)) }
        fn negotiate_service_codec(&self, _: &str, _: ContractFingerprint, _: &[WireCodec]) -> PluginResult<WireCodec> { Ok(WireCodec::Json) }
        fn call_service(&self, _: &str, _: ContractFingerprint, c: WireCodec, _: &str, p: AbiBytes) -> PluginResult<(WireCodec, AbiBytes)> { Ok((c, p)) }
        fn subscribe_event(&self, _: &str, _: WasmEventRole, _: CodecMask, _: u32, _: WasmListenerFlags) -> PluginResult<WasmRegistrationResource> { Ok(WasmRegistrationResource::new(NoopReg)) }
        fn emit_event(&self, _: &str, _: bool, _: WireCodec, _: AbiBytes, _: Option<u64>) -> PluginResult<()> { Ok(()) }
        fn query_event(&self, _: &str, _: bool, _: WireCodec, _: AbiBytes, _: Option<u64>) -> PluginResult<Option<(WireCodec, AbiBytes)>> { Ok(None) }
        fn waterfall_event(&self, _: &str, _: bool, c: WireCodec, p: AbiBytes, _: Option<u64>) -> PluginResult<(WireCodec, AbiBytes)> { Ok((c, p)) }
        fn new_service_realm(&self) -> PluginResult<WasmServiceRealmResource> { Err(PluginError::new("unused")) }
        fn with_isolated_service(&self, _: &str) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
        fn with_service_realms(&self, _: &[(&str, &WasmServiceRealmResource)]) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
        fn scope(&self) -> PluginResult<WasmScopeResource> { Err(PluginError::new("unused")) }
        fn with_child_scope(&self) -> PluginResult<WasmContextResource> { Err(PluginError::new("unused")) }
        fn log(&self, _: WasmLogLevel, _: &str, _: &str) {}
        fn caller_plugin_id(&self) -> Option<String> { None }
        fn caller_has_permission(&self, _: &str) -> bool { false }
        fn container_dir(&self, _: ContainerDirKind) -> PluginResult<String> { Err(PluginError::new("unused")) }
        fn stream_open(&self, _: u32) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> { Err(PluginError::new("unused")) }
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
}
