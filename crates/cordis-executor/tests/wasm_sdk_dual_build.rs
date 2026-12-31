//! Zero-edit tri-target compilation (`static`, native `stabby` `.so`, and
//! `cordis:plugin@0.4.0` Wasm Component backend) plus automatic `rkyv` vs
//! `CBOR`/`JSON` multi-codec negotiation.
#![allow(missing_docs)]

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::{
    Context as CoreContext, Event, FiberState, Plugin, PreparedPlugin, QueryOutcome,
};
use cordis_plugin_sdk::entry::stabby_plugin_descriptor;
use cordis_plugin_sdk::prelude::*;
use cordis_plugin_sdk::{
    AbiBytes, BoxFuture, CodecMask, ConfigError, ContractFingerprint, CordisPluginEntry,
    CordisService, PluginConfig, PluginError, PluginResult, PortableTransport, WasmGuestPlugin,
    WireCodec, cordis_data, cordis_plugin, cordis_service, decode_portable, encode_portable,
};
use parking_lot::Mutex;

// =========================================================================
// Exact same unmodified plugin & contract source (no `.wit`, no `#[cfg]`)
// =========================================================================

#[cordis_data]
#[derive(PartialEq, Eq)]
pub enum DualOp {
    Add { a: i64, b: i64 },
    Mul { a: i64, b: i64 },
    Label(String),
}

#[cordis_data]
#[derive(PartialEq, Eq)]
pub struct DualRequest {
    pub tenant: String,
    pub op: DualOp,
}

#[cordis_data]
#[derive(PartialEq, Eq)]
pub enum DualOutcome {
    Value(i64),
    Text(String),
}

struct DualPingEvent;

impl Event for DualPingEvent {
    const NAME: &'static str = "dual/ping";
    type Args = String;
    type Output = String;
}

#[cordis_service(name = "dual.calc", portable)]
pub trait DualCalc {
    async fn add(&self, a: i64, b: i64) -> PluginResult<i64>;
    async fn evaluate(&self, req: DualRequest) -> PluginResult<DualOutcome>;
}

struct DualCalcImpl {
    factor: i64,
}

impl DualCalc for DualCalcImpl {
    async fn add(&self, a: i64, b: i64) -> PluginResult<i64> {
        Ok((a + b) * self.factor)
    }

    async fn evaluate(&self, req: DualRequest) -> PluginResult<DualOutcome> {
        Ok(match req.op {
            DualOp::Add { a, b } => DualOutcome::Value((a + b) * self.factor),
            DualOp::Mul { a, b } => DualOutcome::Value(a * b * self.factor),
            DualOp::Label(s) => DualOutcome::Text(format!("{}:{}:{}", req.tenant, self.factor, s)),
        })
    }
}

#[cordis_data]
pub struct ProviderCfg {
    pub factor: i64,
}

impl PluginConfig for ProviderCfg {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.factor <= 0 {
            return Err(ConfigError::Message("factor must be positive".to_owned()));
        }
        Ok(())
    }
}

// Single unmodified plugin source usable as static `Plugin`, native `stabby`
// `cdylib` (`stabby_plugin_entry`), and `WasmGuestPlugin` (`cordis:plugin@0.4.0`).
#[cordis_plugin(name = "dual.provider")]
async fn dual_provider(ctx: Context, cfg: ProviderCfg) -> PluginResult {
    let _ = ctx.provide(DualCalcService::new(DualCalcImpl { factor: cfg.factor }))?;
    let factor = cfg.factor;
    let _ = ctx.on_with::<DualPingEvent, _>(
        responder_sync(move |_ctx: CoreContext, payload: String| {
            Ok::<Option<String>, std::convert::Infallible>(Some(format!("pong:{factor}:{payload}")))
        }),
        ListenerOptions::default().global(),
    )?;
    Ok(())
}

/// In-memory multi-codec transport bridging a `DualCalcService` over a
/// negotiated [`WireCodec`] (`Rkyv` for Rust-to-Rust Wasm, `Cbor`/`Json` for
/// polyglot peers), recording the codec used on every call.
struct NegotiatedPortableTransport {
    codec: WireCodec,
    target: DualCalcService,
    calls: Arc<AtomicUsize>,
    last_wire_bytes: Arc<Mutex<Vec<u8>>>,
}

impl PortableTransport for NegotiatedPortableTransport {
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
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last_wire_bytes.lock() = payload.as_slice().to_vec();
        let target = self.target.clone();
        let method = method.to_owned();
        Box::pin(async move {
            let disp = target
                .as_portable_dispatch()
                .ok_or_else(|| PluginError::with_code("not-portable", "missing portable lane"))?;
            let resp = disp.dispatch_portable(method, codec, payload).await?;
            Ok((codec, resp))
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unmodified_plugin_exposes_static_stabby_and_wasm_component_backends() {
    // 1. Fixed WIT world descriptor (`cordis:plugin@0.4.0`) — zero hand-written `.wit`
    let wasm_guest = WasmGuestPlugin::<dual_provider>::new();
    let desc = wasm_guest.descriptor();
    assert_eq!(desc.id, "dual.provider");
    assert_eq!(desc.name, "dual.provider");
    assert_eq!(
        desc.codecs,
        vec![
            WireCodec::Rkyv,
            WireCodec::Postcard,
            WireCodec::Cbor,
            WireCodec::Json,
        ]
    );
    assert!(desc.inject.is_empty());
    assert!(desc.permissions_json.is_none());
    assert!(desc.locales.is_none());

    // 2. Native `stabby` cdylib descriptor & entry table come from the exact same plugin
    let stabby_desc = stabby_plugin_descriptor::<dual_provider>();
    assert_eq!(stabby_desc.name.as_str(), "dual.provider");
    assert_eq!(
        stabby_desc.version.as_str(),
        <dual_provider as CordisPluginEntry>::VERSION
    );

    // 3. Static `cordis_core::Plugin` works identically
    let root = CoreContext::new();
    let handle = root
        .spawn(
            dual_provider
                .prepare_plugin(ProviderCfg { factor: 2 })
                .expect("prepare dual_provider"),
        )
        .await
        .expect("static spawn");
    assert_eq!(handle.state(), FiberState::Active);

    let svc = root
        .try_service::<DualCalcService>()
        .expect("static service");
    assert_eq!(svc.add(3, 4).await.unwrap(), 14);
    assert_eq!(
        svc.evaluate(DualRequest {
            tenant: "alpha".into(),
            op: DualOp::Mul { a: 3, b: 5 },
        })
        .await
        .unwrap(),
        DualOutcome::Value(30)
    );

    handle.dispose().await.expect("dispose static");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_wasm_negotiates_rkyv_while_non_rust_peer_negotiates_cbor_and_json() {
    let provider = DualCalcService::new(DualCalcImpl { factor: 3 });

    let rust_mask = CodecMask::ALL;
    let rust_preferred = [
        WireCodec::Rkyv,
        WireCodec::Postcard,
        WireCodec::Cbor,
        WireCodec::Json,
    ];
    let polyglot_preferred = [WireCodec::Cbor, WireCodec::Json];
    let json_only_preferred = [WireCodec::Json];

    // Rust Wasm Component <-> Rust Host negotiates `WireCodec::Rkyv`
    let rust_codec = rust_mask
        .negotiate(&rust_preferred)
        .expect("rkyv negotiated");
    assert_eq!(rust_codec, WireCodec::Rkyv);

    // Rust Wasm Component <-> Non-Rust peer (Go/C/TS) negotiates `WireCodec::Cbor`
    let cbor_codec = rust_mask
        .negotiate(&polyglot_preferred)
        .expect("cbor negotiated");
    assert_eq!(cbor_codec, WireCodec::Cbor);

    // Rust Wasm Component <-> JSON-only peer negotiates `WireCodec::Json`
    let json_codec = rust_mask
        .negotiate(&json_only_preferred)
        .expect("json negotiated");
    assert_eq!(json_codec, WireCodec::Json);

    for codec in [rust_codec, cbor_codec, json_codec] {
        let calls = Arc::new(AtomicUsize::new(0));
        let last_wire = Arc::new(Mutex::new(Vec::new()));
        let transport: Arc<dyn PortableTransport> = Arc::new(NegotiatedPortableTransport {
            codec,
            target: provider.clone(),
            calls: Arc::clone(&calls),
            last_wire_bytes: Arc::clone(&last_wire),
        });
        let client = DualCalcService::from_portable(transport).expect("portable facade");

        // Async 2-arg call
        assert_eq!(client.add(4, 6).await.unwrap(), 30);

        // Async struct + `#[repr(C, u8)]` enum call
        let out_val = client
            .evaluate(DualRequest {
                tenant: "wasm".into(),
                op: DualOp::Add { a: 10, b: 5 },
            })
            .await
            .unwrap();
        assert_eq!(out_val, DualOutcome::Value(45));

        let out_text = client
            .evaluate(DualRequest {
                tenant: "wasm".into(),
                op: DualOp::Label("ok".into()),
            })
            .await
            .unwrap();
        assert_eq!(out_text, DualOutcome::Text("wasm:3:ok".into()));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Verify wire bytes match the negotiated codec format
        let wire = last_wire.lock().clone();
        let (decoded,): (DualRequest,) = decode_portable(codec, &AbiBytes::from_slice(&wire))
            .expect("wire decode matches codec");
        assert_eq!(decoded.tenant, "wasm");
        if codec == WireCodec::Json {
            let text = std::str::from_utf8(&wire).expect("json wire is utf-8");
            assert!(text.contains("\"wasm\""));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wasm_guest_activation_preserves_pending_convergence_events_and_service_realms() {
    // Verify config validation rejects invalid CBOR/JSON configs before activation
    let bad_cbor = encode_portable(WireCodec::Cbor, &ProviderCfg { factor: 0 }).expect("cbor");
    let decoded_bad: ProviderCfg = decode_portable(WireCodec::Cbor, &bad_cbor).unwrap();
    let err = <dual_provider as CordisPluginEntry>::prepare(decoded_bad)
        .expect_err("invalid config must fail");
    assert!(err.to_string().contains("factor must be positive"));

    // Verify ServiceRealm isolation across two isolated realms activated via
    // `CordisPluginEntry::apply` (one with CBOR config, one with JSON config).
    let root = CoreContext::new();
    let realm_a = root.new_service_realm();
    let realm_b = root.new_service_realm();
    let ctx_a = root
        .with_service_realms([(DualCalcService::SERVICE_NAME, realm_a)])
        .expect("realm a");
    let ctx_b = root
        .with_service_realms([(DualCalcService::SERVICE_NAME, realm_b)])
        .expect("realm b");

    struct PortableHostPlugin {
        codec: WireCodec,
        config_bytes: Vec<u8>,
    }

    impl Plugin for PortableHostPlugin {
        type Config = ();
        type Input = ();
        type PrepareError = std::convert::Infallible;
        type ApplyError = PluginError;

        fn name(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed("dual.provider.wasm")
        }

        fn prepare(&self, _: ()) -> Result<(), Self::PrepareError> {
            Ok(())
        }

        fn apply(
            &self,
            ctx: CoreContext,
            _: &(),
        ) -> impl Future<Output = Result<(), Self::ApplyError>> + Send {
            let codec = self.codec;
            let bytes = self.config_bytes.clone();
            async move {
                let cfg: ProviderCfg = decode_portable(codec, &AbiBytes::from_slice(&bytes))?;
                let prepared = <dual_provider as CordisPluginEntry>::prepare(cfg)
                    .map_err(|e| PluginError::with_code("cordis/config-invalid", e.to_string()))?;
                <dual_provider as CordisPluginEntry>::apply(Context::from_core(ctx), prepared).await
            }
        }
    }

    let observed = Arc::new(Mutex::new(None::<i64>));
    let observed_clone = Arc::clone(&observed);
    struct WaitingConsumer {
        observed: Arc<Mutex<Option<i64>>>,
    }
    impl Plugin for WaitingConsumer {
        type Config = ();
        type Input = ();
        type PrepareError = std::convert::Infallible;
        type ApplyError = PluginError;
        fn name(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed("dual.consumer")
        }
        fn inject(&self) -> cordis_core::InjectSpec {
            cordis_core::InjectSpec::none().require(DualCalcService::SERVICE_NAME)
        }
        fn prepare(&self, _: ()) -> Result<(), Self::PrepareError> {
            Ok(())
        }
        fn apply(
            &self,
            ctx: CoreContext,
            _: &(),
        ) -> impl Future<Output = Result<(), Self::ApplyError>> + Send {
            let observed = Arc::clone(&self.observed);
            async move {
                let sdk_ctx = Context::from_core(ctx);
                let calc = sdk_ctx.service::<DualCalcService>()?;
                let sum = calc.add(2, 3).await?;
                *observed.lock() = Some(sum);
                Ok(())
            }
        }
    }

    // Spawn consumer in tenant-a BEFORE provider -> starts Pending
    let consumer_handle = ctx_a
        .spawn(PreparedPlugin::from_input(
            WaitingConsumer {
                observed: observed_clone,
            },
            (),
        ))
        .await
        .expect("spawn waiting consumer");
    assert_eq!(consumer_handle.state(), FiberState::Pending);

    // Spawn provider in tenant-b (JSON config) -> must NOT satisfy tenant-a consumer
    let cfg_b = encode_portable(WireCodec::Json, &ProviderCfg { factor: 10 }).expect("json cfg");
    let prov_b = ctx_b
        .spawn(PreparedPlugin::from_input(
            PortableHostPlugin {
                codec: WireCodec::Json,
                config_bytes: cfg_b.as_slice().to_vec(),
            },
            (),
        ))
        .await
        .expect("spawn tenant-b provider");
    assert_eq!(prov_b.state(), FiberState::Active);
    assert_eq!(consumer_handle.state(), FiberState::Pending);

    // Spawn provider in tenant-a (CBOR config) -> tenant-a consumer converges to Active
    let cfg_a = encode_portable(WireCodec::Cbor, &ProviderCfg { factor: 4 }).expect("cbor cfg");
    let prov_a = ctx_a
        .spawn(PreparedPlugin::from_input(
            PortableHostPlugin {
                codec: WireCodec::Cbor,
                config_bytes: cfg_a.as_slice().to_vec(),
            },
            (),
        ))
        .await
        .expect("spawn tenant-a provider");
    assert_eq!(prov_a.state(), FiberState::Active);
    assert_eq!(
        consumer_handle.ready().await.expect("consumer converges"),
        FiberState::Active
    );
    assert_eq!(*observed.lock(), Some(20));

    // Global responder registered by provider responds to host event query
    let answer = root
        .query::<DualPingEvent>(cordis_core::Routing::Unscoped, "hello".to_owned())
        .await
        .expect("query event");
    assert!(matches!(
        answer,
        QueryOutcome::Answer(ref s) if s.starts_with("pong:") && s.ends_with(":hello")
    ));

    consumer_handle.dispose().await.unwrap();
    prov_a.dispose().await.unwrap();
    prov_b.dispose().await.unwrap();
}
