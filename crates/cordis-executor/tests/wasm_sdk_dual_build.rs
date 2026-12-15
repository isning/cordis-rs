//! Ticket 09 integration tests: zero-edit tri-target compilation (`static`,
//! native `stabby` `.so`, and `cordis:plugin@0.2.0` Wasm Component backend)
//! plus automatic `rkyv` vs `CBOR`/`JSON` multi-codec negotiation.
#![allow(missing_docs)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::{Context as CoreContext, Event, FiberState, Plugin, PreparedPlugin, QueryOutcome};
use cordis_plugin_sdk::prelude::*;
use cordis_plugin_sdk::{
    ConfigError, CordisPortableCodec, CordisServiceContract, POLYGLOT_CODECS, PluginConfig,
    PluginError, PluginResult, PortableTransport, RUST_WASM_CODECS, WasmGuestPlugin, WireCodec,
    cordis_data, cordis_plugin, cordis_service, encode_cbor, encode_json, negotiate_codec,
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

#[cordis_service(name = "dual.calc")]
pub trait DualCalc {
    fn sync_add(&self, a: i64, b: i64) -> i64;
    async fn evaluate(&self, req: DualRequest) -> DualOutcome;
}

struct DualCalcImpl {
    factor: i64,
}

impl DualCalc for DualCalcImpl {
    fn sync_add(&self, a: i64, b: i64) -> i64 {
        (a + b) * self.factor
    }

    async fn evaluate(&self, req: DualRequest) -> DualOutcome {
        match req.op {
            DualOp::Add { a, b } => DualOutcome::Value((a + b) * self.factor),
            DualOp::Mul { a, b } => DualOutcome::Value(a * b * self.factor),
            DualOp::Label(s) => DualOutcome::Text(format!("{}:{}:{}", req.tenant, self.factor, s)),
        }
    }
}

#[cordis_data]
pub struct ProviderCfg {
    pub factor: i64,
}

impl PluginConfig for ProviderCfg {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.factor <= 0 {
            return Err(ConfigError::invalid("factor must be positive"));
        }
        Ok(())
    }
}

// Single unmodified plugin source exporting static `Plugin`, native `stabby`
// `cdylib` (`cordis_stabby_plugin_entry_v1`), and `WasmGuestPlugin`
// (`cordis:plugin@0.2.0`).
#[cordis_plugin(name = "dual.provider", export = true)]
async fn dual_provider(ctx: Context, cfg: ProviderCfg) -> PluginResult {
    let _ = ctx.provide(DualCalcService::new(DualCalcImpl { factor: cfg.factor }))?;
    let factor = cfg.factor;
    let _ = ctx.on_with::<DualPingEvent, _>(
        responder_sync(move |_ctx: CoreContext, payload: String| {
            Ok::<Option<String>, std::convert::Infallible>(Some(format!(
                "pong:{factor}:{payload}"
            )))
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
    fn codec(&self) -> WireCodec {
        self.codec
    }

    fn invoke_sync(
        &self,
        method: &str,
        payload: cordis_plugin_sdk::AlignedBytes16,
    ) -> Result<cordis_plugin_sdk::AlignedBytes16, PluginError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last_wire_bytes.lock() = payload.as_slice().to_vec();
        let target = self.target.clone();
        let codec = self.codec;
        let method = method.to_owned();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(async move { target.dispatch_portable(&method, codec, payload.as_slice()).await })
        })
    }

    fn invoke<'a>(
        &'a self,
        method: &'a str,
        payload: cordis_plugin_sdk::AlignedBytes16,
    ) -> Pin<Box<dyn Future<Output = Result<cordis_plugin_sdk::AlignedBytes16, PluginError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last_wire_bytes.lock() = payload.as_slice().to_vec();
        Box::pin(async move {
            self.target
                .dispatch_portable(method, self.codec, payload.as_slice())
                .await
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unmodified_plugin_exposes_static_stabby_and_wasm_component_backends() {
    // 1. Fixed WIT world descriptor (`cordis:plugin@0.2.0`) — zero hand-written `.wit`
    let desc = dual_provider::descriptor();
    assert_eq!(desc.id, "dual.provider");
    assert_eq!(desc.world, "cordis:plugin@0.2.0");
    assert_eq!(desc.codecs, RUST_WASM_CODECS);
    assert!(desc.inject.is_empty());

    // 2. Native `stabby` cdylib descriptor is emitted from the exact same plugin
    let stabby_desc = __cordis_stabby_export_dual_provider::cordis_stabby_plugin_entry_v1();
    assert_eq!(stabby_desc.name.as_str(), "dual.provider");

    // 3. Static `cordis_core::Plugin` works identically
    let root = CoreContext::new();
    let handle = root
        .spawn(PreparedPlugin::from_input(
            dual_provider,
            ProviderCfg { factor: 2 },
        ))
        .await
        .expect("static spawn");
    assert_eq!(handle.state(), FiberState::Active);

    let svc = root
        .try_service::<DualCalcService>()
        .expect("static service");
    assert_eq!(svc.sync_add(3, 4), 14);
    assert_eq!(
        svc.evaluate(DualRequest {
            tenant: "alpha".into(),
            op: DualOp::Mul { a: 3, b: 5 },
        })
        .await,
        DualOutcome::Value(30)
    );

    // Native zero-serialization endpoint round-trip matches static behavior
    struct RawEndpointGuard {
        ptr: *mut std::ffi::c_void,
        drop_fn: extern "C" fn(*mut std::ffi::c_void),
    }
    impl Drop for RawEndpointGuard {
        fn drop(&mut self) {
            (self.drop_fn)(self.ptr);
        }
    }
    let (raw_ep, drop_ep) = (*svc).clone().into_native_endpoint();
    // Declared before `native_client` so `native_client` drops first on both
    // normal return and assertion panic unwind.
    let ep_guard = RawEndpointGuard {
        ptr: raw_ep,
        drop_fn: drop_ep,
    };
    extern "C" fn noop_release(_: *mut std::ffi::c_void) {}
    let lease = cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiNativeServiceLease {
        endpoint_ptr: raw_ep,
        lease_data: std::ptr::null_mut(),
        drop_lease: Some(noop_release),
    };
    let native_client = unsafe { DualCalcService::from_native_endpoint(lease) };
    assert_eq!(native_client.sync_add(3, 4), 14);
    assert_eq!(
        native_client
            .evaluate(DualRequest {
                tenant: "alpha".into(),
                op: DualOp::Label("zero-copy".into()),
            })
            .await,
        DualOutcome::Text("alpha:2:zero-copy".into())
    );
    drop(native_client);
    drop(ep_guard);

    handle.dispose().await.expect("dispose static");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_wasm_negotiates_rkyv_while_non_rust_peer_negotiates_cbor_and_json() {
    let provider = DualCalcService::new(DualCalcImpl { factor: 3 });

    // Rust Wasm Component <-> Rust Host negotiates `WireCodec::Rkyv`
    let rust_codec = negotiate_codec(RUST_WASM_CODECS, RUST_WASM_CODECS).expect("rkyv negotiated");
    assert_eq!(rust_codec, WireCodec::Rkyv);

    // Rust Wasm Component <-> Non-Rust peer (Go/C/TS) negotiates `WireCodec::Cbor`
    let cbor_codec = negotiate_codec(RUST_WASM_CODECS, POLYGLOT_CODECS).expect("cbor negotiated");
    assert_eq!(cbor_codec, WireCodec::Cbor);

    // Rust Wasm Component <-> JSON-only peer negotiates `WireCodec::Json`
    let json_codec = negotiate_codec(RUST_WASM_CODECS, &[WireCodec::Json]).expect("json negotiated");
    assert_eq!(json_codec, WireCodec::Json);

    for codec in [rust_codec, cbor_codec, json_codec] {
        let calls = Arc::new(AtomicUsize::new(0));
        let last_wire = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(NegotiatedPortableTransport {
            codec,
            target: provider.clone(),
            calls: Arc::clone(&calls),
            last_wire_bytes: Arc::clone(&last_wire),
        });
        let client = DualCalcService::from_portable_transport(transport);

        // Sync 2-arg call
        assert_eq!(client.sync_add(4, 6), 30);

        // Async struct + `#[repr(C, u8)]` enum call
        let out_val = client
            .evaluate(DualRequest {
                tenant: "wasm".into(),
                op: DualOp::Add { a: 10, b: 5 },
            })
            .await;
        assert_eq!(out_val, DualOutcome::Value(45));

        let out_text = client
            .evaluate(DualRequest {
                tenant: "wasm".into(),
                op: DualOp::Label("ok".into()),
            })
            .await;
        assert_eq!(out_text, DualOutcome::Text("wasm:3:ok".into()));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Verify wire bytes match the negotiated codec format
        let wire = last_wire.lock().clone();
        let decoded = DualRequest::decode_wire(codec, &wire).expect("wire decode matches codec");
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
    let root = CoreContext::new();
    let bad_cbor = encode_cbor(&ProviderCfg { factor: 0 }).expect("encode bad cbor");
    let err = dual_provider::activate_portable(
        Context::from_core(root.clone()),
        WireCodec::Cbor,
        &bad_cbor,
    )
    .await
    .expect_err("invalid config must fail");
    assert_eq!(err.code.as_deref(), Some("cordis/config-invalid"));

    // Verify ServiceRealm isolation across two isolated realms activated via
    // `WasmGuestPlugin::activate_portable` (one with CBOR config, one with JSON config).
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
                dual_provider::activate_portable(Context::from_core(ctx), codec, &bytes).await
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
                *observed.lock() = Some(calc.sync_add(2, 3));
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
    let cfg_b = encode_json(&ProviderCfg { factor: 10 }).expect("json cfg");
    let prov_b = ctx_b
        .spawn(PreparedPlugin::from_input(
            PortableHostPlugin {
                codec: WireCodec::Json,
                config_bytes: cfg_b,
            },
            (),
        ))
        .await
        .expect("spawn tenant-b provider");
    assert_eq!(prov_b.state(), FiberState::Active);
    assert_eq!(consumer_handle.state(), FiberState::Pending);

    // Spawn provider in tenant-a (CBOR config) -> tenant-a consumer converges to Active
    let cfg_a = encode_cbor(&ProviderCfg { factor: 4 }).expect("cbor cfg");
    let prov_a = ctx_a
        .spawn(PreparedPlugin::from_input(
            PortableHostPlugin {
                codec: WireCodec::Cbor,
                config_bytes: cfg_a,
            },
            (),
        ))
        .await
        .expect("spawn tenant-a provider");
    assert_eq!(prov_a.state(), FiberState::Active);
    assert_eq!(consumer_handle.ready().await.expect("ready"), FiberState::Active);
    assert_eq!(*observed.lock(), Some(20));

    // Typed global Responder event registered by WasmGuestPlugin answers from root
    let root_sdk = Context::from_core(root.clone());
    let answer = root_sdk
        .query::<DualPingEvent>(Routing::Scoped(root.scope().clone().into()), "hello".to_owned())
        .await
        .expect("query responder");
    assert!(
        matches!(
            answer,
            QueryOutcome::Answer(ref s) if s == "pong:4:hello" || s == "pong:10:hello"
        ),
        "expected responder answer, got {answer:?}"
    );

    prov_a.dispose().await.expect("dispose prov_a");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while consumer_handle.state() != FiberState::Pending && std::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    assert_eq!(consumer_handle.state(), FiberState::Pending);
    prov_b.dispose().await.expect("dispose prov_b");
    consumer_handle.dispose().await.expect("dispose consumer");
}
