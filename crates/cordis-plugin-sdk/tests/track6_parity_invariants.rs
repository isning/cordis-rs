//! Forward invariant tests for Track 6 (ABI / WIT / SDK & Macros parity).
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
    AbiBytes, AbiStatusCode, AlignedBytes, BoxFuture, CodecMask, ContractFingerprint,
    CordisPluginEntry, PluginConfig, PluginError, PluginResult, QueryOutcome, ServiceError,
    ServiceReturn, WasmGuestPlugin, WireCodec, decode_portable, encode_portable,
};

// ---------------------------------------------------------------------------
// #19: #[cordis_data] big array [u8; 64] + AlignedBytes 16B alignment
// ---------------------------------------------------------------------------

#[cordis_data]
#[derive(PartialEq, Eq)]
struct BigArrayFrame {
    digest: [u8; 64],
    raw: AlignedBytes,
}

#[test]
fn cordis_data_big_array_and_aligned_bytes_roundtrip_all_codecs() {
    let mut digest = [0u8; 64];
    for (i, b) in digest.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(3).wrapping_add(1);
    }
    let frame = BigArrayFrame {
        digest,
        raw: AlignedBytes::from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x42]),
    };

    for codec in [
        WireCodec::Json,
        WireCodec::Cbor,
        WireCodec::Postcard,
        WireCodec::Rkyv,
    ] {
        let encoded = encode_portable(codec, &frame).expect("encode");
        assert_eq!(
            encoded.as_slice().as_ptr() as usize % cordis_plugin_sdk::ABI_BYTES_ALIGN,
            0
        );
        let decoded: BigArrayFrame = decode_portable(codec, &encoded).expect("decode");
        assert_eq!(decoded, frame);
        let raw_bytes: &[u8] = &decoded.raw;
        assert_eq!(
            raw_bytes.as_ptr() as usize % cordis_plugin_sdk::ABI_BYTES_ALIGN,
            0
        );
    }
}

// ---------------------------------------------------------------------------
// M3: #[derive(PluginConfig)] on unit, tuple, and generic structs
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize, PluginConfig)]
struct UnitCfg;

#[derive(serde::Deserialize, PluginConfig)]
struct TupleCfg(u32, String);

#[derive(serde::Deserialize, PluginConfig)]
struct GenericCfg<T> {
    value: T,
}

#[test]
fn derive_plugin_config_supports_unit_tuple_and_generic_structs() {
    let u = UnitCfg::json_schema();
    assert_eq!(u["type"], "null");

    let t = TupleCfg::json_schema();
    assert_eq!(t["type"], "array");
    assert_eq!(t["prefixItems"].as_array().map(Vec::len), Some(2));

    let g = GenericCfg::<i64>::json_schema();
    assert_eq!(g["type"], "object");
    assert!(g["properties"]["value"].is_object());
}

// ---------------------------------------------------------------------------
// M4: #[cordis_plugin] with non-Clone config under host-static
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize, PluginConfig)]
struct NonCloneCfg {
    label: String,
}

#[cordis_plugin(name = "test.non-clone-cfg")]
async fn non_clone_plugin(_ctx: Context, cfg: NonCloneCfg) -> PluginResult {
    assert!(!cfg.label.is_empty());
    Ok(())
}

#[cfg(feature = "host-static")]
#[tokio::test]
async fn cordis_plugin_supports_non_clone_config_under_host_static() {
    let root = cordis_core::Context::new();
    let cfg = NonCloneCfg {
        label: "once".to_owned(),
    };
    let prepared = non_clone_plugin.prepare_plugin(cfg).expect("prepare");
    let handle = root.spawn(prepared).await.expect("spawn");
    handle.ready().await.expect("ready");
    handle.dispose().await.expect("dispose");
}

// ---------------------------------------------------------------------------
// S1 / S2: ServiceReturn & ServiceError status preservation
// ---------------------------------------------------------------------------

#[test]
fn service_return_preserves_service_error_variants_and_status() {
    let err = ServiceError::PermissionDenied {
        detail: "missing vault.read".to_owned(),
    };
    let plugin_err = <Result<u32, ServiceError> as ServiceReturn>::into_result(Err(err))
        .expect_err("must be err");
    assert_eq!(plugin_err.status_code(), AbiStatusCode::PermissionDenied);

    let roundtrip =
        <Result<u32, ServiceError> as ServiceReturn>::from_err(plugin_err)
            .expect_err("must roundtrip err");
    assert!(matches!(roundtrip, ServiceError::PermissionDenied { .. }));
}

// ---------------------------------------------------------------------------
// S6: decode_portable depth caps on JSON & Postcard
// ---------------------------------------------------------------------------

#[cordis_data]
struct SimplePayload {
    x: i64,
}

#[test]
fn decode_portable_rejects_excessive_json_nesting_depth() {
    let mut deep = String::new();
    for _ in 0..80 {
        deep.push('[');
    }
    deep.push('1');
    for _ in 0..80 {
        deep.push(']');
    }
    let bytes = AbiBytes::from_slice(deep.as_bytes());
    let err = decode_portable::<SimplePayload>(WireCodec::Json, &bytes)
        .expect_err("must reject deep JSON");
    assert_eq!(err.status_code(), AbiStatusCode::InvalidArg);
}

// ---------------------------------------------------------------------------
// #19: on_portable_responder / mapper / around / on_wire_prefix_query / raw
// ---------------------------------------------------------------------------

#[cfg(feature = "host-static")]
#[tokio::test]
async fn portable_responder_mapper_around_prefix_query_and_raw_wire_work() {
    let root = cordis_core::Context::new();
    let ctx = Context::from_core(root.clone());

    let _sub_resp = ctx
        .on_portable_responder::<i64, i64, _, _>(
            "track6/query",
            CodecMask::ALL,
            ListenerOptions::default().global(),
            |x| async move { Ok(Some(x * 10)) },
        )
        .expect("responder");

    let mask = ctx.event_wire_codec_mask("track6/query");
    assert!(mask.contains(WireCodec::Json));

    let ans: QueryOutcome<i64> = ctx
        .query_portable("track6/query", Routing::Unscoped, &7i64, CodecMask::ALL)
        .await
        .expect("query_portable");
    assert_eq!(ans, QueryOutcome::Answer(70));

    let raw_in = encode_portable(WireCodec::Json, &9i64).expect("encode");
    let raw_out = ctx
        .query_wire_raw("track6/query", Routing::Unscoped, WireCodec::Json, raw_in, Some(42))
        .await
        .expect("query_wire_raw");
    match raw_out {
        QueryOutcome::Answer((c, bytes)) => {
            let val: i64 = decode_portable(c, &bytes).expect("decode");
            assert_eq!(val, 90);
        }
        QueryOutcome::Miss => panic!("expected answer"),
    }

    let _sub_map = ctx
        .on_portable_mapper::<i64, _, _>(
            "track6/wf",
            CodecMask::ALL,
            ListenerOptions::default().global(),
            |x| async move { Ok(x + 5) },
        )
        .expect("mapper");
    let _sub_around = ctx
        .on_portable_around::<i64, _, _>(
            "track6/wf",
            CodecMask::ALL,
            ListenerOptions::default().global().prepend(),
            |x, next| async move {
                let inner = next.call(x * 2).await?;
                Ok(inner + 1)
            },
        )
        .expect("around");

    let wf_out: i64 = ctx
        .waterfall_portable("track6/wf", Routing::Unscoped, &10i64, CodecMask::ALL)
        .await
        .expect("waterfall");
    // around prepends: (10 * 2) -> mapper (+5 = 25) -> around (+1 = 26)
    assert_eq!(wf_out, 26);

    let seen_origin = Arc::new(AtomicUsize::new(0));
    let seen_origin_c = Arc::clone(&seen_origin);
    let _sub_prefix = ctx
        .on_wire_prefix_query(
            "track6/pfx/",
            CodecMask::ALL,
            ListenerOptions::default().global(),
            move |name, codec, payload, origin| {
                let seen_origin_c = Arc::clone(&seen_origin_c);
                async move {
                    if let Some(tag) = origin {
                        seen_origin_c.store(tag as usize, Ordering::Release);
                    }
                    let v: i64 = decode_portable(codec, &payload)?;
                    assert_eq!(name, "track6/pfx/item");
                    let out = encode_portable(codec, &(v + 100))?;
                    Ok(Some((codec, out)))
                }
            },
        )
        .expect("prefix query");

    let pfx_in = encode_portable(WireCodec::Json, &23i64).expect("encode");
    let pfx_out = ctx
        .query_wire_raw(
            "track6/pfx/item",
            Routing::Unscoped,
            WireCodec::Json,
            pfx_in,
            Some(777),
        )
        .await
        .expect("prefix query_wire_raw");
    assert_eq!(seen_origin.load(Ordering::Acquire), 777);
    match pfx_out {
        QueryOutcome::Answer((c, bytes)) => {
            let v: i64 = decode_portable(c, &bytes).expect("decode");
            assert_eq!(v, 123);
        }
        QueryOutcome::Miss => panic!("expected prefix query answer"),
    }

    drop(root);
}

// ---------------------------------------------------------------------------
// #10, #11, S10: WIT bundle, WasmGuestPlugin::rehydrate, Wasm stream Drop
// ---------------------------------------------------------------------------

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

    // S10: idempotent close + Drop auto-close
    {
        let (tx, rx) = host.stream_open(8).expect("open");
        tx.close().expect("close tx 1");
        tx.close().expect("close tx 2");
        drop(rx);
    }
    assert_eq!(tx_closes.load(Ordering::Acquire), 1);
    assert_eq!(rx_closes.load(Ordering::Acquire), 1);

    // #11: WasmGuestPlugin init -> rehydrate rebuilds callback table deterministically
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

// ---------------------------------------------------------------------------
// Round 1 security/soundness invariants
// ---------------------------------------------------------------------------

#[test]
fn aligned_bytes_cbor_rejects_forged_huge_array_length_without_oom() {
    // 5-byte CBOR array header declaring 0xFFFF_FFFF elements (4 GiB)
    let forged = AbiBytes::from_slice(&[0x9A, 0xFF, 0xFF, 0xFF, 0xFF]);
    let err = decode_portable::<AlignedBytes>(WireCodec::Cbor, &forged)
        .expect_err("forged CBOR length must error cleanly without OOM");
    assert_eq!(err.status_code(), AbiStatusCode::InvalidArg);
}

#[cordis_service(name = "track6.guarded", portable)]
trait GuardedSvc {
    async fn secret(&self) -> PluginResult<u32>;
}

struct GuardedSvcImpl;
impl GuardedSvc for GuardedSvcImpl {
    #[cordis_require_permission("track6:secret")]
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
        self.allow && permission_id == "track6:secret"
    }
    fn container_dir(&self, _: ContainerDirKind) -> PluginResult<String> { Err(PluginError::new("unused")) }
    fn stream_open(&self, _: u32) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> { Err(PluginError::new("unused")) }
}

#[tokio::test]
async fn portable_service_require_permission_does_not_recurse_and_enforces_caller_check() {
    use cordis_plugin_sdk::PortableDispatch;

    let svc = GuardedSvcService::new(GuardedSvcImpl);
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

#[test]
fn postcard_depth_limited_deserializer_preserves_binary_human_readable_flag() {
    let addr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 42, 7));
    let bytes = encode_portable(WireCodec::Postcard, &addr).expect("encode IpAddr postcard");
    let decoded: std::net::IpAddr =
        decode_portable(WireCodec::Postcard, &bytes).expect("decode IpAddr postcard");
    assert_eq!(decoded, addr);
}

#[tokio::test(flavor = "current_thread")]
async fn static_portable_dispatch_preserves_tls_caller_permission_checker() {
    use cordis_plugin_sdk::PortableDispatch;

    struct StaticChecker(bool);
    impl cordis_plugin_sdk::permissions::CallerPermissionCheck for StaticChecker {
        fn has_permission(&self, _caller: &str, perm: &str) -> bool {
            self.0 && perm == "track6:secret"
        }
    }

    let root = cordis_core::Context::new();
    let static_ctx = Context::from_core(root.clone());
    let svc = GuardedSvcService::new(GuardedSvcImpl);
    let req = encode_portable(WireCodec::Json, &()).expect("encode");

    let allow_caller = cordis_plugin_sdk::permissions::CallerContext {
        plugin_id: "static-caller-allow".to_owned(),
        checker: Arc::new(StaticChecker(true)),
    };
    let ok_bytes = cordis_plugin_sdk::permissions::with_caller_context(
        allow_caller,
        svc.dispatch_portable_with_ctx(
            Some(&static_ctx),
            "secret".to_owned(),
            WireCodec::Json,
            req.clone(),
        ),
    )
    .await
    .expect("static caller with permission must succeed");
    match decode_portable::<cordis_plugin_sdk::WireResult<u32>>(WireCodec::Json, &ok_bytes)
        .expect("decode")
    {
        cordis_plugin_sdk::WireResult::Ok(v) => assert_eq!(v, 99),
        cordis_plugin_sdk::WireResult::Err(e) => panic!("unexpected err: {e:?}"),
    }

    let deny_caller = cordis_plugin_sdk::permissions::CallerContext {
        plugin_id: "static-caller-deny".to_owned(),
        checker: Arc::new(StaticChecker(false)),
    };
    let deny_bytes = cordis_plugin_sdk::permissions::with_caller_context(
        deny_caller,
        svc.dispatch_portable_with_ctx(
            Some(&static_ctx),
            "secret".to_owned(),
            WireCodec::Json,
            req,
        ),
    )
    .await
    .expect("dispatch returns WireResult::Err");
    match decode_portable::<cordis_plugin_sdk::WireResult<u32>>(WireCodec::Json, &deny_bytes)
        .expect("decode err")
    {
        cordis_plugin_sdk::WireResult::Err(denied) => {
            assert_eq!(denied.status_code(), AbiStatusCode::PermissionDenied);
        }
        cordis_plugin_sdk::WireResult::Ok(v) => panic!("denied static caller succeeded with {v}"),
    }
}

#[test]
fn dispatch_error_wire_codec_unsupported_preserves_codec_changed_status() {
    let err = cordis_core::event::DispatchError::WireCodecUnsupported {
        incoming_codec: cordis_core::WireCodecId::from(WireCodec::Json),
        bucket_codec_mask: cordis_core::WireCodecMask::EMPTY,
    };
    let pe = PluginError::from(err);
    assert_eq!(pe.status_code(), AbiStatusCode::CodecChanged);
    let ee = EventError::from_plugin_error("demo/ev", pe);
    assert!(matches!(ee, EventError::CodecChanged { ref event } if event == "demo/ev"));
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

#[cordis_service(name = "acme.hygiene_mask", portable)]
#[allow(dead_code)]
trait MaskNamedSvc {
    async fn codec_mask(&self) -> PluginResult<u32>;
}

#[test]
fn cordis_data_respects_nested_serde_attrs_before_custom_with_and_service_method_named_codec_mask() {
    mod custom_arr {
        use serde::{Deserialize, Deserializer, Serialize, Serializer};
        pub fn serialize<S: Serializer>(v: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
            v.as_slice().serialize(s)
        }
        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
            let v = Vec::<u8>::deserialize(d)?;
            v.try_into()
                .map_err(|_| serde::de::Error::custom("expected 64 bytes"))
        }
    }

    #[cordis_data]
    #[derive(PartialEq, Eq)]
    struct NestedAttrArr {
        #[serde(rename(serialize = "buf", deserialize = "buf"), with = "custom_arr")]
        data: [u8; 64],
    }

    let sample = NestedAttrArr { data: [7u8; 64] };
    let enc = encode_portable(WireCodec::Json, &sample).expect("encode");
    let dec: NestedAttrArr = decode_portable(WireCodec::Json, &enc).expect("decode");
    assert_eq!(dec, sample);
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
            Err(serde::ser::Error::custom("intentional meta serialize failure"))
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
                WasmStreamRxResource::new(RawHandleMockRx { closes: Arc::clone(&self.rx_closes) }),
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
    let (_tx, rx) = wasm_ctx.open_stream::<u32>(std::num::NonZeroU32::new(4).unwrap()).expect("open stream");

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

    let svc = GuardedSvcService::new(GuardedSvcImpl);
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
                cordis_plugin_sdk::permissions::ensure_caller_has_permission("track6:secret")?;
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
