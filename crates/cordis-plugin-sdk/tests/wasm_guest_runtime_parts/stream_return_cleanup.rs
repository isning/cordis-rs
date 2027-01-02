use super::*;

#[test]
fn stream_return_encoder_exports_and_rolls_back_wasm_rx_on_encode_failure_even_without_ctx() {
    use cordis_plugin_sdk::ffi_transfer::CordisFfiTransfer;
    use cordis_plugin_sdk::portable_codec::PortableReturnEncoder;

    struct ExportableMockRx {
        exports: Arc<AtomicUsize>,
        direct_closes: Arc<AtomicUsize>,
    }
    impl WasmStreamRxOps for ExportableMockRx {
        fn recv(&self) -> PluginResult<Option<(WireCodec, AbiBytes)>> {
            Ok(Some((
                WireCodec::Json,
                encode_portable(WireCodec::Json, &77u32).expect("encode frame"),
            )))
        }
        fn grant(&self, _credit: u32) -> PluginResult<()> {
            Ok(())
        }
        fn close(&self) -> PluginResult<()> {
            self.direct_closes.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn export(&self) -> PluginResult<(u64, u64)> {
            self.exports.fetch_add(1, Ordering::AcqRel);
            Ok((999, 7777))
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
        exports: Arc<AtomicUsize>,
        direct_closes: Arc<AtomicUsize>,
        rollbacks: Arc<AtomicUsize>,
        attaches: Arc<AtomicUsize>,
    }
    impl WasmHostOps for RawStreamHost {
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
            Ok((
                WasmStreamTxResource::new(MockTx(Arc::clone(&self.tx_closes))),
                WasmStreamRxResource::new(ExportableMockRx {
                    exports: Arc::clone(&self.exports),
                    direct_closes: Arc::clone(&self.direct_closes),
                }),
            ))
        }
        fn attach_stream_rx(
            &self,
            rx_handle: u64,
            transfer_token: u64,
        ) -> PluginResult<WasmStreamRxResource> {
            if (rx_handle, transfer_token) != (999, 7777) {
                return Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    "mismatched stream export token",
                ));
            }
            self.attaches.fetch_add(1, Ordering::AcqRel);
            Ok(WasmStreamRxResource::new(ExportableMockRx {
                exports: Arc::clone(&self.exports),
                direct_closes: Arc::clone(&self.direct_closes),
            }))
        }
        fn rollback_stream_rx(&self, rx_handle: u64, transfer_token: u64) -> PluginResult<()> {
            assert_eq!((rx_handle, transfer_token), (999, 7777));
            self.rollbacks.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    let exports = Arc::new(AtomicUsize::new(0));
    let direct_closes = Arc::new(AtomicUsize::new(0));
    let rollbacks = Arc::new(AtomicUsize::new(0));
    let attaches = Arc::new(AtomicUsize::new(0));
    let wasm_ctx = Context::from_wasm(
        WasmContextResource::new(Arc::new(RawStreamHost {
            tx_closes: Arc::new(AtomicUsize::new(0)),
            exports: Arc::clone(&exports),
            direct_closes: Arc::clone(&direct_closes),
            rollbacks: Arc::clone(&rollbacks),
            attaches: Arc::clone(&attaches),
        })),
        Arc::new(cordis_plugin_sdk::WasmPluginRuntime::new()),
    );

    // 1. Failed return serialization exports once, disarms local drop-close, and rolls back via host.
    let (_tx, rx) = wasm_ctx
        .open_stream::<u32>(std::num::NonZeroU32::new(4).unwrap())
        .expect("open stream");

    let enc = PortableReturnEncoder::<(FailingMeta, cordis_plugin_sdk::CordisStreamRx<u32>)>::new();
    let err = enc
        .encode_return(None, WireCodec::Json, Ok((FailingMeta, rx)))
        .expect_err("meta serialize failure must propagate");
    assert_eq!(err.status_code(), AbiStatusCode::InvalidArg);
    assert_eq!(exports.load(Ordering::Acquire), 1);
    assert_eq!(direct_closes.load(Ordering::Acquire), 0);
    assert_eq!(
        rollbacks.load(Ordering::Acquire),
        1,
        "exported Wasm stream-rx must be rolled back on encode failure even when ctx is None"
    );

    // 2. Committed transfer exports `(rx_handle, transfer_token)` without rolling back and re-attaches cleanly.
    let (_tx2, rx2) = wasm_ctx
        .open_stream::<u32>(std::num::NonZeroU32::new(4).unwrap())
        .expect("open stream 2");
    let abi_handle = rx2
        .into_abi_with_ctx(Some(&wasm_ctx), WireCodec::Json)
        .expect("commit export");
    assert_eq!(abi_handle.rx_handle, 999);
    assert_eq!(abi_handle.transfer_token, 7777);
    assert_eq!(rollbacks.load(Ordering::Acquire), 1);

    let reattached = cordis_plugin_sdk::CordisStreamRx::<u32>::from_abi(abi_handle, &wasm_ctx)
        .expect("attach_stream_rx");
    assert_eq!(attaches.load(Ordering::Acquire), 1);
    let exec = cordis_plugin_sdk::WasmExecutor::new();
    assert_eq!(exec.block_on(reattached.recv()).unwrap().unwrap(), Some(77));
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
    const PERMISSIONS: &'static [&'static str] = &["fs:read"];
    const LOCALES: Option<&'static str> = Some("locales");

    fn apply(_ctx: Context, cfg: CodecCfg) -> BoxFuture<'static, PluginResult> {
        Box::pin(async move {
            if cfg.label == "fail-apply" {
                return Err(PluginError::with_status(
                    AbiStatusCode::Internal,
                    "apply rejected",
                ));
            }
            assert!(!cfg.label.is_empty());
            Ok(())
        })
    }
}

#[test]
fn wasm_guest_init_and_rehydrate_support_cbor_postcard_and_reject_rkyv() {
    let guest = WasmGuestPlugin::<CodecCfgPlugin>::new();
    let desc = guest.descriptor();
    assert_eq!(desc.permissions_json.as_deref(), Some("[\"fs:read\"]"));
    assert_eq!(desc.locales.as_deref(), Some("locales"));

    let mk_host = || {
        WasmContextResource::new(Arc::new(RehydrateHost {
            provided_cb_ids: Arc::new(parking_lot::Mutex::new(Vec::new())),
            tx_closes: Arc::new(AtomicUsize::new(0)),
            rx_closes: Arc::new(AtomicUsize::new(0)),
        }))
    };

    // Failed apply leaves guest Uninitialized so subsequent valid init succeeds.
    let fail_json = serde_json::to_vec(&CodecCfg {
        label: "fail-apply".to_owned(),
    })
    .expect("json encode");
    assert_eq!(
        guest
            .init(mk_host(), WireCodec::Json, &fail_json)
            .expect_err("apply failure")
            .status_code(),
        AbiStatusCode::Internal
    );

    let cfg = CodecCfg {
        label: "cbor-cfg".to_owned(),
    };
    let mut cbor_buf = Vec::new();
    ciborium::ser::into_writer(&cfg, &mut cbor_buf).expect("cbor encode");
    guest
        .init(mk_host(), WireCodec::Cbor, &cbor_buf)
        .expect("CBOR config init");

    let postcard_buf = postcard::to_allocvec(&CodecCfg {
        label: "postcard-cfg".to_owned(),
    })
    .expect("postcard encode");
    guest
        .rehydrate(mk_host(), WireCodec::Postcard, &postcard_buf)
        .expect("Postcard config rehydrate");

    let mut trailing_pc = postcard_buf;
    trailing_pc.push(0x99);
    assert!(
        WasmGuestPlugin::<CodecCfgPlugin>::new()
            .init(mk_host(), WireCodec::Postcard, &trailing_pc)
            .is_err()
    );

    let rkyv_err = WasmGuestPlugin::<CodecCfgPlugin>::new()
        .init(mk_host(), WireCodec::Rkyv, b"raw")
        .expect_err("rkyv config must be rejected");
    assert_eq!(rkyv_err.status_code(), AbiStatusCode::CodecUnsupported);

    let mut cbor_trail = cbor_buf;
    cbor_trail.push(0x00);
    assert_eq!(
        WasmGuestPlugin::<CodecCfgPlugin>::new()
            .init(mk_host(), WireCodec::Cbor, &cbor_trail)
            .unwrap_err()
            .status_code(),
        AbiStatusCode::InvalidArg
    );

    for (codec, bad_bytes) in [
        (WireCodec::Json, &b"{bad"[..]),
        (WireCodec::Cbor, &[0xFF][..]),
        (WireCodec::Postcard, &[0xFF; 12][..]),
    ] {
        assert_eq!(
            WasmGuestPlugin::<CodecCfgPlugin>::new()
                .init(mk_host(), codec, bad_bytes)
                .unwrap_err()
                .status_code(),
            AbiStatusCode::InvalidArg
        );
    }

    let huge_cfg = vec![b' '; cordis_plugin_sdk::BoundaryLimits::DEFAULT.max_payload_bytes + 1];
    assert_eq!(
        WasmGuestPlugin::<CodecCfgPlugin>::new()
            .init(mk_host(), WireCodec::Json, &huge_cfg)
            .unwrap_err()
            .status_code(),
        AbiStatusCode::QuotaExceeded
    );
}
