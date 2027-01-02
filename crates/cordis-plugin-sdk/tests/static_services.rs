//! Static service contract tests for `#[cordis_data]` and `#[cordis_service]`.
#![cfg(feature = "host-static")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::{Context as CoreContext, FiberState};
use cordis_plugin_sdk::prelude::*;
use parking_lot::Mutex;

/// DTO struct annotated with `#[cordis_data]`.
#[cordis_data]
#[derive(PartialEq, Eq)]
struct CalcRequest {
    lhs: i64,
    rhs: i64,
    op: CalcOp,
}

/// DTO enum annotated with `#[cordis_data]` (defaults to `#[repr(C, u8)]` for
/// native Rust `match` ergonomics).
#[cordis_data]
#[derive(PartialEq, Eq)]
enum CalcOp {
    Add,
    Mul { scale: i64 },
}

/// Idiomatic sync + async service trait annotated with `#[cordis_service]`.
#[cordis_service(name = "sdk.test.calc")]
trait Calculator: Send + Sync + 'static {
    /// Synchronous method.
    fn tag(&self) -> String;
    /// Asynchronous method taking a `#[cordis_data]` DTO.
    async fn eval(&self, req: CalcRequest) -> Result<i64, PluginError>;
}

struct CalcImpl {
    tag: String,
    calls: Arc<AtomicUsize>,
}

impl Calculator for CalcImpl {
    fn tag(&self) -> String {
        self.tag.clone()
    }

    async fn eval(&self, req: CalcRequest) -> Result<i64, PluginError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        // Native Rust `match` on `#[cordis_data]` enum.
        match req.op {
            CalcOp::Add => Ok(req.lhs + req.rhs),
            CalcOp::Mul { scale } => Ok((req.lhs * req.rhs) * scale),
        }
    }
}

#[derive(Clone, PluginConfig)]
struct ProviderCfg {
    tag: String,
    calls: Arc<AtomicUsize>,
}

#[cordis_plugin(name = "sdk.test.calc_provider", export = false)]
async fn calc_provider(ctx: Context, cfg: ProviderCfg) -> PluginResult {
    let _pub = ctx.provide(CalculatorService::new(CalcImpl {
        tag: cfg.tag,
        calls: cfg.calls,
    }))?;
    Ok(())
}

#[derive(Clone, PluginConfig)]
struct ConsumerCfg {
    results: Arc<Mutex<Vec<(String, i64)>>>,
}

#[cordis_plugin(name = "sdk.test.calc_consumer", inject = ["sdk.test.calc"], export = false)]
async fn calc_consumer(ctx: Context, cfg: ConsumerCfg) -> PluginResult {
    let calc = ctx.service::<CalculatorService>()?;
    let tag = calc.tag();
    let sum = calc
        .eval(CalcRequest {
            lhs: 3,
            rhs: 4,
            op: CalcOp::Add,
        })
        .await?;
    let scaled = calc
        .eval(CalcRequest {
            lhs: 2,
            rhs: 5,
            op: CalcOp::Mul { scale: 10 },
        })
        .await?;
    cfg.results.lock().push((tag, sum + scaled));
    Ok(())
}

#[tokio::test]
async fn provider_and_consumer_converge_and_reconverge_on_restart_and_withdrawal() {
    let root = CoreContext::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let results = Arc::new(Mutex::new(Vec::new()));

    // 1. Spawn consumer first -> Pending while `sdk.test.calc` is absent.
    let consumer = root
        .spawn(
            calc_consumer
                .prepare_plugin(ConsumerCfg {
                    results: Arc::clone(&results),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(consumer.state(), FiberState::Pending);

    // 2. Spawn provider -> consumer converges Pending -> Active and invokes sync + async methods.
    let provider = root
        .spawn(
            calc_provider
                .prepare_plugin(ProviderCfg {
                    tag: "v1".to_owned(),
                    calls: Arc::clone(&calls),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(provider.ready().await.unwrap(), FiberState::Active);
    assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);
    assert_eq!(*results.lock(), vec![("v1".to_owned(), 107)]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 3. Updating provider (v1 -> v2) re-converges consumer cleanly onto the fresh service occurrence.
    provider
        .update(
            calc_provider
                .prepare_change(ProviderCfg {
                    tag: "v2".to_owned(),
                    calls: Arc::clone(&calls),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(consumer.ready().await.unwrap(), FiberState::Active);
    assert_eq!(
        *results.lock(),
        vec![("v1".to_owned(), 107), ("v2".to_owned(), 107)]
    );

    // 4. Disposing provider withdraws the service and transitions consumer back to Pending.
    provider.dispose().await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while consumer.state() != FiberState::Pending && std::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    assert_eq!(consumer.state(), FiberState::Pending);
    assert!(root.try_service::<CalculatorService>().is_err());

    consumer.dispose().await.unwrap();
}

#[tokio::test]
async fn service_realm_isolation_works_transparently_for_sdk_plugins() {
    let root = CoreContext::new();
    let realm_a = root.new_service_realm();
    let realm_b = root.new_service_realm();

    let ctx_a = root
        .with_service_realms([(CalculatorService::SERVICE_NAME, realm_a)])
        .unwrap();
    let ctx_b = root
        .with_service_realms([(CalculatorService::SERVICE_NAME, realm_b)])
        .unwrap();

    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));
    let res_a = Arc::new(Mutex::new(Vec::new()));
    let res_b = Arc::new(Mutex::new(Vec::new()));

    let prov_a = ctx_a
        .spawn(
            calc_provider
                .prepare_plugin(ProviderCfg {
                    tag: "tenant-a".to_owned(),
                    calls: Arc::clone(&calls_a),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let prov_b = ctx_b
        .spawn(
            calc_provider
                .prepare_plugin(ProviderCfg {
                    tag: "tenant-b".to_owned(),
                    calls: Arc::clone(&calls_b),
                })
                .unwrap(),
        )
        .await
        .unwrap();

    let cons_a = ctx_a
        .spawn(
            calc_consumer
                .prepare_plugin(ConsumerCfg {
                    results: Arc::clone(&res_a),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let cons_b = ctx_b
        .spawn(
            calc_consumer
                .prepare_plugin(ConsumerCfg {
                    results: Arc::clone(&res_b),
                })
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(cons_a.ready().await.unwrap(), FiberState::Active);
    assert_eq!(cons_b.ready().await.unwrap(), FiberState::Active);
    assert_eq!(*res_a.lock(), vec![("tenant-a".to_owned(), 107)]);
    assert_eq!(*res_b.lock(), vec![("tenant-b".to_owned(), 107)]);

    // Root default realm does not see either isolated tenant service.
    assert!(root.try_service::<CalculatorService>().is_err());

    cons_a.dispose().await.unwrap();
    cons_b.dispose().await.unwrap();
    prov_a.dispose().await.unwrap();
    prov_b.dispose().await.unwrap();
}

/// Service exercising default `async fn` bodies and wildcard parameter hygiene
/// when a user parameter is named `arg_1`.
#[cordis_service(name = "sdk.test.default_async_and_hygiene")]
pub trait DefaultAsyncAndHygiene: Send + Sync {
    /// Default async method body wrapped in `async move`.
    async fn greet_default(&self, name: &str) -> String {
        format!("default-hello:{name}")
    }

    /// Sync method mixing a wildcard parameter with a user parameter named `arg_1`.
    fn wildcard_with_arg_1(&self, _: u32, arg_1: u32) -> u32;

    /// Async default method mixing a wildcard parameter with a user parameter named `arg_1`.
    async fn async_wildcard_with_arg_1(&self, _: u32, arg_1: u32) -> u32 {
        arg_1.saturating_mul(2)
    }
}

struct DefaultAsyncImpl;

impl DefaultAsyncAndHygiene for DefaultAsyncImpl {
    fn wildcard_with_arg_1(&self, _: u32, arg_1: u32) -> u32 {
        arg_1 + 10
    }
}

#[tokio::test]
async fn cordis_service_default_async_body_and_wildcard_arg_hygiene_work() {
    let svc = DefaultAsyncAndHygieneService::new(DefaultAsyncImpl);
    assert_eq!(svc.greet_default("cordis").await, "default-hello:cordis");
    assert_eq!(svc.wildcard_with_arg_1(999, 7), 17);
    assert_eq!(svc.async_wildcard_with_arg_1(999, 21).await, 42);
}

#[cordis_data]
#[serde(
    rename_all = "camelCase",
    crate = "::cordis_plugin_sdk::__private::serde"
)]
#[derive(PartialEq, Eq)]
struct CamelCaseDto {
    user_id: u64,
}

#[test]
fn cordis_data_respects_explicit_crate_after_other_serde_options() {
    let dto = CamelCaseDto { user_id: 42 };
    let json = serde_json::to_string(&dto).expect("serialize camelCase DTO");
    assert_eq!(json, r#"{"userId":42}"#);
}

#[allow(non_camel_case_types)]
#[cordis_service(name = "sdk.test.raw_ident", service_struct = RawMatchService)]
trait r#match: Send + Sync + 'static {
    fn ping(&self) -> u32;
}

struct RawIdentImpl;

impl r#match for RawIdentImpl {
    fn ping(&self) -> u32 {
        7
    }
}

#[test]
fn cordis_service_supports_raw_identifier_trait_names() {
    let svc = RawMatchService::new(RawIdentImpl);
    assert_eq!(svc.ping(), 7);
}

#[tokio::test]
async fn service_publication_handle_set_republishes_through_native_bridge() {
    use cordis_plugin_abi::bytes::AbiBytes;
    use cordis_plugin_abi::core_bridge::{
        BridgedPublicationHandle, BridgedPublicationOps, NativeBridgeOps, NativeBridgeService,
        ProvideServiceRequest, RegisterEventRequest,
    };
    use cordis_plugin_abi::future::AbiFuture;
    use cordis_plugin_abi::stabby_v1::{AbiEnvelope, AbiNativeServiceLease, AbiTypeReport};
    use cordis_plugin_abi::v1::{AbiError, AbiStatusCode, WireCodec};

    struct MockBridgedPub {
        set_count: Arc<AtomicUsize>,
        unpub_count: Arc<AtomicUsize>,
    }

    impl BridgedPublicationOps for MockBridgedPub {
        fn set(&self, request: ProvideServiceRequest) -> Result<(), AbiError> {
            assert_eq!(request.name, "sdk.test.calc");
            assert!(
                request.static_native.is_some(),
                "static plugin in-place set must populate static_native lane"
            );
            assert!(
                request.native_abi.is_none(),
                "static plugin in-place set must not fabricate cross-cdylib Arc<S> native_abi lane"
            );
            self.set_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn remove(&self) -> Result<(), AbiError> {
            self.unpub_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct MockBridge {
        provide_count: Arc<AtomicUsize>,
        set_count: Arc<AtomicUsize>,
        unpub_count: Arc<AtomicUsize>,
    }

    impl NativeBridgeOps for MockBridge {
        fn provide_service(
            &self,
            _ctx: &cordis_core::Context,
            request: ProvideServiceRequest,
        ) -> Result<BridgedPublicationHandle, AbiError> {
            assert_eq!(request.name, "sdk.test.calc");
            assert!(
                request.static_native.is_some(),
                "static plugin publication must populate static_native lane"
            );
            assert!(
                request.native_abi.is_none(),
                "static plugin publication must not fabricate cross-cdylib Arc<S> native_abi lane"
            );
            self.provide_count.fetch_add(1, Ordering::SeqCst);
            Ok(BridgedPublicationHandle::new(Arc::new(MockBridgedPub {
                set_count: Arc::clone(&self.set_count),
                unpub_count: Arc::clone(&self.unpub_count),
            })))
        }

        fn lookup_native(
            &self,
            _ctx: &cordis_core::Context,
            _name: &str,
            _abi_report: &AbiTypeReport,
        ) -> Result<AbiNativeServiceLease, AbiError> {
            Err(AbiError::new(
                AbiStatusCode::NotFound,
                "cordis/not-found",
                "not found",
            ))
        }

        fn register_event(
            &self,
            _ctx: &cordis_core::Context,
            _request: RegisterEventRequest<'_>,
        ) -> Result<u64, AbiError> {
            Ok(1)
        }

        fn emit_event(
            &self,
            _ctx: &cordis_core::Context,
            _event_name: &str,
            _routing: cordis_core::event::Routing,
            _codec: WireCodec,
            _payload: AbiBytes,
            _origin_tag: Option<u64>,
        ) -> AbiFuture<()> {
            AbiFuture::ok(())
        }

        fn query_event(
            &self,
            _ctx: &cordis_core::Context,
            _event_name: &str,
            _routing: cordis_core::event::Routing,
            _codec: WireCodec,
            _payload: AbiBytes,
            _origin_tag: Option<u64>,
        ) -> AbiFuture<cordis_plugin_abi::stabby_v1::stabby::option::Option<AbiEnvelope>> {
            AbiFuture::ok(cordis_plugin_abi::stabby_v1::stabby::option::Option::None())
        }

        fn waterfall_event(
            &self,
            _ctx: &cordis_core::Context,
            _event_name: &str,
            _routing: cordis_core::event::Routing,
            _codec: WireCodec,
            _payload: AbiBytes,
            _origin_tag: Option<u64>,
        ) -> AbiFuture<AbiEnvelope> {
            AbiFuture::err(AbiError::new(
                AbiStatusCode::Unavailable,
                "cordis/unused",
                "unused in test",
            ))
        }
    }

    let provide_count = Arc::new(AtomicUsize::new(0));
    let set_count = Arc::new(AtomicUsize::new(0));
    let unpub_count = Arc::new(AtomicUsize::new(0));

    let root = cordis_core::Context::new();
    let _bridge_pub = root
        .provide(Arc::new(NativeBridgeService::new(Arc::new(MockBridge {
            provide_count: Arc::clone(&provide_count),
            set_count: Arc::clone(&set_count),
            unpub_count: Arc::clone(&unpub_count),
        }))))
        .unwrap();

    let sdk_ctx = Context::from_core(root.clone());
    let handle = sdk_ctx
        .provide(CalculatorService::new(CalcImpl {
            tag: "v1".to_owned(),
            calls: Arc::new(AtomicUsize::new(0)),
        }))
        .unwrap();
    assert_eq!(provide_count.load(Ordering::SeqCst), 1);
    assert_eq!(set_count.load(Ordering::SeqCst), 0);
    assert_eq!(unpub_count.load(Ordering::SeqCst), 0);

    // `set()` must atomically replace the bridged lanes in place without a transient withdraw/republish.
    handle
        .set(CalculatorService::new(CalcImpl {
            tag: "v2".to_owned(),
            calls: Arc::new(AtomicUsize::new(0)),
        }))
        .unwrap();
    assert_eq!(provide_count.load(Ordering::SeqCst), 1);
    assert_eq!(set_count.load(Ordering::SeqCst), 1);
    assert_eq!(unpub_count.load(Ordering::SeqCst), 0);

    handle.remove().unwrap();
    assert_eq!(provide_count.load(Ordering::SeqCst), 1);
    assert_eq!(set_count.load(Ordering::SeqCst), 1);
    assert_eq!(unpub_count.load(Ordering::SeqCst), 1);
}

#[test]
fn unbridged_direct_publication_and_static_bridged_stream_fail_closed_table() {
    use cordis_plugin_abi::v1::{AbiStatusCode, WireCodec};
    use cordis_plugin_sdk::ffi_transfer::{AbiStreamRxHandle, CordisFfiTransfer};
    use cordis_plugin_sdk::stream::CordisStreamRx;
    use core::num::NonZeroU32;

    let root = cordis_core::Context::new();
    let sdk_ctx = Context::from_core(root.clone());

    // 1. Without `NativeBridgeService`, `Context::provide` exercises `DirectPublicationOps` (`provide`, `set`, `remove`).
    let direct_handle = sdk_ctx
        .provide(CalculatorService::new(CalcImpl {
            tag: "direct-v1".to_owned(),
            calls: Arc::new(AtomicUsize::new(0)),
        }))
        .expect("direct static provide");
    assert_eq!(
        sdk_ctx.service::<CalculatorService>().unwrap().tag(),
        "direct-v1"
    );
    direct_handle
        .set(CalculatorService::new(CalcImpl {
            tag: "direct-v2".to_owned(),
            calls: Arc::new(AtomicUsize::new(0)),
        }))
        .expect("direct static set");
    assert_eq!(
        sdk_ctx.service::<CalculatorService>().unwrap().tag(),
        "direct-v2"
    );
    direct_handle.remove().expect("direct static remove");
    assert!(sdk_ctx.service::<CalculatorService>().is_err());

    // 2. `CordisStreamRx` materialized as `StaticBridged` without `NativeBridgeService` fails closed with `Unavailable`.
    let make_rx = || {
        CordisStreamRx::<u32>::from_abi(
            AbiStreamRxHandle {
                rx_handle: 42,
                transfer_token: 0,
                codec: WireCodec::Rkyv as u8,
            },
            &sdk_ctx,
        )
        .expect("materialize StaticBridged stream rx")
    };
    fn block_on_ready<F: core::future::Future>(fut: F) -> F::Output {
        let mut fut = core::pin::pin!(fut);
        let mut cx = core::task::Context::from_waker(std::task::Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            core::task::Poll::Ready(out) => out,
            core::task::Poll::Pending => panic!("unexpected Poll::Pending"),
        }
    }
    assert_eq!(
        block_on_ready(make_rx().recv()).unwrap_err().status,
        AbiStatusCode::Unavailable as u32
    );
    let Err(arch_err) = block_on_ready(make_rx().recv_archived()) else {
        panic!("recv_archived fails without bridge");
    };
    assert_eq!(arch_err.status, AbiStatusCode::Unavailable as u32);
    assert_eq!(
        make_rx()
            .grant(NonZeroU32::new(4).unwrap())
            .unwrap_err()
            .status,
        AbiStatusCode::Unavailable as u32
    );
    assert_eq!(
        make_rx().close().unwrap_err().status,
        AbiStatusCode::Unavailable as u32
    );

    // 3. Native stream credit cap enforces `MAX_STREAM_CREDIT`.
    let (_tx, rx) = sdk_ctx
        .open_stream::<u32>(NonZeroU32::new(4).unwrap())
        .expect("open native stream");
    let overflow_err = rx
        .grant(NonZeroU32::new(cordis_plugin_abi::v1::MAX_STREAM_CREDIT).unwrap())
        .expect_err("grant past MAX_STREAM_CREDIT must fail with QuotaExceeded");
    assert_eq!(overflow_err.status, AbiStatusCode::QuotaExceeded as u32);
    rx.close().expect("close native stream rx");
}
