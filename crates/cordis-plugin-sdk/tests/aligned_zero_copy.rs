//! Target-agnostic zero-copy and portable codec invariant tests:
//! - 16-byte aligned `AbiBytes` + zero-copy `ArchivedView<T>` validation
//! - `#[cordis_data]` across all 4 codecs (`Rkyv`, `Postcard`, `Cbor`, `Json`)
//! - `#[cordis_service(portable)]` async-only transport + dispatch
//! - `WasmGuestPlugin` + `WasmHostOps` resource lifecycle & LIFO cleanups
//! - `export_plugin!` + `make_stabby_entry` ABI version check

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cordis_permissions_contract::ContainerDirKind;
use cordis_plugin_abi::bytes::{ABI_BYTES_ALIGN, AbiBytes, ArchivedView};
use cordis_plugin_abi::v1::{AbiStatusCode, CodecMask, ContractFingerprint, LogLevel, WireCodec};
use cordis_plugin_sdk::entry::WasmGuestPlugin;
use cordis_plugin_sdk::portable_codec::{PortableTransport, decode_portable, encode_portable};
use cordis_plugin_sdk::prelude::*;
use cordis_plugin_sdk::wasm_host::{
    TypedHandleSlab, WasmCloseReason, WasmContextResource, WasmEventRole, WasmHostOps,
    WasmListenerFlags, WasmRegistrationOps, WasmRegistrationResource, WasmScopeResource,
    WasmServiceRealmResource, WasmStreamRxResource, WasmStreamTxResource,
};

#[cordis_data]
#[derive(PartialEq, Eq)]
struct AlignedBlob {
    id: u64,
    label: String,
    bytes: Vec<u8>,
}

#[cordis_service(name = "test.zero_copy.blob_service", portable)]
trait BlobStore: Send + Sync + 'static {
    async fn echo_aligned(&self, req: AlignedBlob) -> PluginResult<AlignedBlob>;
}

struct InMemoryBlobStore;

impl BlobStore for InMemoryBlobStore {
    async fn echo_aligned(&self, mut req: AlignedBlob) -> PluginResult<AlignedBlob> {
        req.label.push_str(":echoed");
        Ok(req)
    }
}

struct DirectPortableTransport {
    codec: WireCodec,
    target: Arc<BlobStoreService>,
}

impl PortableTransport for DirectPortableTransport {
    fn negotiate_codec(
        &self,
        _service: &str,
        _fingerprint: ContractFingerprint,
    ) -> PluginResult<WireCodec> {
        Ok(self.codec)
    }

    fn invoke_raw_async(
        &self,
        _service: &str,
        _fingerprint: ContractFingerprint,
        codec: WireCodec,
        method: &str,
        payload: AbiBytes,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>> {
        assert_eq!(
            (payload.as_ptr() as usize) % ABI_BYTES_ALIGN,
            0,
            "AbiBytes must be 16-byte aligned across portable transport"
        );
        let target = Arc::clone(&self.target);
        let method = method.to_owned();
        Box::pin(async move {
            let disp = target.as_portable_dispatch().expect("portable dispatch");
            let out = disp.dispatch_portable(method, codec, payload).await?;
            assert_eq!((out.as_ptr() as usize) % ABI_BYTES_ALIGN, 0);
            Ok((codec, out))
        })
    }
}

#[test]
fn abi_bytes_and_archived_view_zero_copy_roundtrip() {
    let blob = AlignedBlob {
        id: 99,
        label: "cordis".to_owned(),
        bytes: vec![1, 2, 3, 4, 5],
    };

    for codec in [
        WireCodec::Rkyv,
        WireCodec::Postcard,
        WireCodec::Cbor,
        WireCodec::Json,
    ] {
        let encoded = encode_portable(codec, &blob).expect("encode");
        assert_eq!((encoded.as_ptr() as usize) % ABI_BYTES_ALIGN, 0);
        let decoded: AlignedBlob = decode_portable(codec, &encoded).expect("decode");
        assert_eq!(decoded, blob);

        if codec == WireCodec::Rkyv {
            let view = ArchivedView::<AlignedBlob>::access(encoded).expect("validate ArchivedView");
            assert_eq!(view.id.to_native(), 99);
            assert_eq!(view.label.as_str(), "cordis");
            assert_eq!(view.bytes.as_slice(), &[1, 2, 3, 4, 5]);
        }
    }
}

#[tokio::test]
async fn portable_service_roundtrips_across_all_codecs() {
    let server = Arc::new(BlobStoreService::new(InMemoryBlobStore));
    for codec in [
        WireCodec::Rkyv,
        WireCodec::Postcard,
        WireCodec::Cbor,
        WireCodec::Json,
    ] {
        let transport: Arc<dyn PortableTransport> = Arc::new(DirectPortableTransport {
            codec,
            target: Arc::clone(&server),
        });
        let client = BlobStoreService::from_portable(transport).expect("portable client");
        let resp = client
            .echo_aligned(AlignedBlob {
                id: 7,
                label: "hello".to_owned(),
                bytes: vec![9, 8],
            })
            .await
            .expect("call succeeds");
        assert_eq!(resp.id, 7);
        assert_eq!(resp.label, "hello:echoed");
        assert_eq!(resp.bytes, vec![9, 8]);
    }
}

// ---------------------------------------------------------------------------
// WasmGuestPlugin + WasmHostOps resource lifecycle test
// ---------------------------------------------------------------------------

struct MockReg(Arc<AtomicBool>);
impl WasmRegistrationOps for MockReg {
    fn unregister(&self) -> PluginResult<()> {
        self.0.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct MockWasmHost {
    provided_cb: parking_lot::Mutex<Option<u32>>,
    unregistered: Arc<AtomicBool>,
    realms: TypedHandleSlab<u32>,
    scopes: TypedHandleSlab<u32>,
}

impl WasmHostOps for MockWasmHost {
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
        *self.provided_cb.lock() = Some(callback_id);
        Ok(WasmRegistrationResource::new(MockReg(Arc::clone(
            &self.unregistered,
        ))))
    }
    fn service_codec_mask(&self, _service_name: &str) -> PluginResult<CodecMask> {
        Ok(CodecMask::ALL)
    }
    fn call_service(
        &self,
        _service_name: &str,
        _contract_fingerprint: Option<ContractFingerprint>,
        _codec: WireCodec,
        _method: &str,
        _payload: AbiBytes,
    ) -> PluginResult<(WireCodec, AbiBytes)> {
        Err(PluginError::with_status(
            AbiStatusCode::NotFound,
            "not implemented in mock",
        ))
    }
    fn subscribe_event(
        &self,
        _event_name: &str,
        _role: WasmEventRole,
        _codecs: CodecMask,
        _callback_id: u32,
        _flags: WasmListenerFlags,
    ) -> PluginResult<WasmRegistrationResource> {
        Ok(WasmRegistrationResource::new(MockReg(Arc::new(
            AtomicBool::new(false),
        ))))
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
        Ok(WasmServiceRealmResource::from_lease(self.realms.insert(1)))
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
        Ok(WasmScopeResource::from_lease(self.scopes.insert(1)))
    }
    fn with_child_scope(&self) -> PluginResult<WasmContextResource> {
        Err(PluginError::new("unused"))
    }
    fn log(&self, _level: LogLevel, _target: &str, _message: &str) {}
    fn caller_plugin_id(&self) -> Option<String> {
        Some("caller.test".to_owned())
    }
    fn caller_has_permission(&self, permission_id: &str) -> bool {
        permission_id == "custom:allow"
    }
    fn container_dir(&self, _kind: ContainerDirKind) -> PluginResult<String> {
        Ok("/tmp/cordis-mock".to_owned())
    }
    fn stream_open(
        &self,
        _initial_credit: u32,
    ) -> PluginResult<(WasmStreamTxResource, WasmStreamRxResource)> {
        Err(PluginError::new("unused"))
    }
}

static WASM_CLEANUP_ORDER: AtomicUsize = AtomicUsize::new(0);

#[cordis_plugin(
    name = "sdk.test.wasm_guest",
    version = "0.2.0",
    safe_unload = true,
    export = true
)]
async fn wasm_guest_sample(ctx: Context) -> PluginResult {
    assert_eq!(ctx.caller_plugin_id().as_deref(), Some("caller.test"));
    assert!(ctx.caller_has_permission("custom:allow"));
    assert!(!ctx.caller_has_permission("custom:deny"));
    let _pub = ctx
        .provide(BlobStoreService::new(InMemoryBlobStore))
        .map_err(|e| PluginError::new(e.to_string()))?;
    ctx.effect_sync(|| {
        WASM_CLEANUP_ORDER.fetch_add(1, Ordering::SeqCst);
    })?;
    ctx.effect(|| async {
        WASM_CLEANUP_ORDER.fetch_add(10, Ordering::SeqCst);
    })?;
    Ok(())
}

#[test]
fn wasm_guest_plugin_lifecycle_and_stabby_entry_work() {
    WASM_CLEANUP_ORDER.store(0, Ordering::SeqCst);
    let host = Arc::new(MockWasmHost {
        provided_cb: parking_lot::Mutex::new(None),
        unregistered: Arc::new(AtomicBool::new(false)),
        realms: TypedHandleSlab::new(),
        scopes: TypedHandleSlab::new(),
    });
    let guest = WasmGuestPlugin::<wasm_guest_sample>::new();
    let desc = guest.descriptor();
    assert_eq!(desc.id, "sdk.test.wasm_guest");
    assert_eq!(desc.version, "0.2.0");
    assert!(desc.permissions_json.is_none());
    assert!(desc.locales.is_none());

    guest
        .init(
            WasmContextResource::new(Arc::clone(&host) as _),
            WireCodec::Json,
            b"",
        )
        .expect("wasm guest init");

    let cb_id = host
        .provided_cb
        .lock()
        .expect("service callback registered");
    let req_payload = encode_portable(
        WireCodec::Postcard,
        &(AlignedBlob {
            id: 5,
            label: "wasm".to_owned(),
            bytes: vec![1, 2],
        },),
    )
    .expect("encode request");
    let resp_bytes = guest
        .invoke_service(
            cb_id,
            "echo_aligned".to_owned(),
            WireCodec::Postcard,
            req_payload,
        )
        .expect("invoke service");
    let resp: cordis_plugin_sdk::WireResult<AlignedBlob, PluginError> =
        decode_portable(WireCodec::Postcard, &resp_bytes).expect("decode response");
    match resp {
        cordis_plugin_sdk::WireResult::Ok(b) => assert_eq!(b.label, "wasm:echoed"),
        cordis_plugin_sdk::WireResult::Err(e) => panic!("unexpected err: {e}"),
    }

    guest.dispose(WasmCloseReason::Dispose).expect("dispose");
    assert_eq!(WASM_CLEANUP_ORDER.load(Ordering::SeqCst), 11);

    #[cfg(not(target_arch = "wasm32"))]
    {
        use cordis_plugin_abi::stabby_v1::{ABI_FLAG_SAFE_UNLOAD, ABI_VERSION};
        use cordis_plugin_abi::v1::AbiOutcome;
        let ok = cordis_plugin_sdk::entry::make_stabby_entry::<wasm_guest_sample>(ABI_VERSION);
        match ok {
            AbiOutcome::Ok(entry) => {
                assert_eq!(entry.abi_version, ABI_VERSION);
                let d = match (entry.descriptor)() {
                    AbiOutcome::Ok(desc) => desc,
                    other => panic!("expected Ok AbiPluginDescriptor, got {other:?}"),
                };
                assert_eq!(d.name.as_str(), "sdk.test.wasm_guest");
                assert_eq!(d.flags & ABI_FLAG_SAFE_UNLOAD, ABI_FLAG_SAFE_UNLOAD);
                assert!(Option::<cordis_plugin_abi::bytes::AbiStr>::from(d.permissions).is_none());
                assert!(Option::<cordis_plugin_abi::bytes::AbiStr>::from(d.locales).is_none());
            }
            _ => panic!("expected Ok StabbyPluginEntry"),
        }
        let mismatch = cordis_plugin_sdk::entry::make_stabby_entry::<wasm_guest_sample>(999);
        assert!(matches!(mismatch, AbiOutcome::Err(e) if e.status == AbiStatusCode::AbiMismatch));
    }
}
