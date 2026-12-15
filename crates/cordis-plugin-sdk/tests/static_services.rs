//! Static service contract tests for `#[cordis_data]` and `#[cordis_service]`.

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
#[serde(rename_all = "camelCase", crate = "::cordis_plugin_sdk::__private::serde")]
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

static DROP_PANIC_RET_LIVE: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
struct PanicOnDropBorrowedArg {
    panic_on_drop: bool,
}

impl Drop for PanicOnDropBorrowedArg {
    fn drop(&mut self) {
        if self.panic_on_drop {
            panic!("intentional borrowed-arg drop panic");
        }
    }
}

impl cordis_plugin_sdk::CordisFfiTransfer for PanicOnDropBorrowedArg {
    type Abi = bool;
    const ABI_REPORT: &'static cordis_plugin_sdk::AbiTypeReport =
        <bool as cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT;
    fn into_abi(self) -> Self::Abi {
        let flag = self.panic_on_drop;
        std::mem::forget(self);
        flag
    }
    fn from_abi(abi: Self::Abi) -> Self {
        Self { panic_on_drop: abi }
    }
}

impl cordis_plugin_sdk::CordisPortableCodec for PanicOnDropBorrowedArg {
    fn encode_wire(
        &self,
        codec: cordis_plugin_sdk::WireCodec,
    ) -> Result<cordis_plugin_sdk::AlignedBytes16, cordis_plugin_sdk::PluginError> {
        self.panic_on_drop.encode_wire(codec)
    }
    fn decode_wire(
        codec: cordis_plugin_sdk::WireCodec,
        bytes: &[u8],
    ) -> Result<Self, cordis_plugin_sdk::PluginError> {
        Ok(Self {
            panic_on_drop: bool::decode_wire(codec, bytes)?,
        })
    }
}

struct TrackedAbiReturn;

impl Drop for TrackedAbiReturn {
    fn drop(&mut self) {
        DROP_PANIC_RET_LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

struct TrackedReturn;

impl TrackedReturn {
    fn new() -> Self {
        DROP_PANIC_RET_LIVE.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for TrackedReturn {
    fn drop(&mut self) {
        DROP_PANIC_RET_LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

impl cordis_plugin_sdk::CordisFfiTransfer for TrackedReturn {
    type Abi = TrackedAbiReturn;
    const ABI_REPORT: &'static cordis_plugin_sdk::AbiTypeReport =
        <() as cordis_plugin_sdk::CordisFfiTransfer>::ABI_REPORT;
    fn into_abi(self) -> Self::Abi {
        std::mem::forget(self);
        TrackedAbiReturn
    }
    fn from_abi(abi: Self::Abi) -> Self {
        std::mem::forget(abi);
        Self
    }
}

impl cordis_plugin_sdk::CordisPortableCodec for TrackedReturn {
    fn encode_wire(
        &self,
        codec: cordis_plugin_sdk::WireCodec,
    ) -> Result<cordis_plugin_sdk::AlignedBytes16, cordis_plugin_sdk::PluginError> {
        ().encode_wire(codec)
    }
    fn decode_wire(
        codec: cordis_plugin_sdk::WireCodec,
        bytes: &[u8],
    ) -> Result<Self, cordis_plugin_sdk::PluginError> {
        <() as cordis_plugin_sdk::CordisPortableCodec>::decode_wire(codec, bytes)?;
        Ok(Self::new())
    }
}

#[cordis_service(name = "sdk.test.sync_drop_panic_no_leak")]
trait SyncDropPanicNoLeak: Send + Sync + 'static {
    fn handle(&self, arg: &PanicOnDropBorrowedArg) -> TrackedReturn;
}

struct SyncDropPanicNoLeakImpl;

impl SyncDropPanicNoLeak for SyncDropPanicNoLeakImpl {
    fn handle(&self, _arg: &PanicOnDropBorrowedArg) -> TrackedReturn {
        TrackedReturn::new()
    }
}

#[test]
fn sync_ffi_trampoline_drops_return_value_when_borrowed_arg_drop_panics() {
    DROP_PANIC_RET_LIVE.store(0, Ordering::SeqCst);
    let (ep_ptr, drop_ep) =
        SyncDropPanicNoLeakService::new(SyncDropPanicNoLeakImpl).into_native_endpoint();
    let lease = cordis_plugin_sdk::__private::cordis_plugin_abi::stabby_v1::AbiNativeServiceLease {
        endpoint_ptr: ep_ptr,
        lease_data: ep_ptr,
        drop_lease: Some(drop_ep),
    };
    let client = unsafe { SyncDropPanicNoLeakService::from_native_endpoint(lease) };
    let arg = PanicOnDropBorrowedArg { panic_on_drop: true };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = client.handle(&arg);
    }));
    // Prevent our local test arg from panicking outside catch_unwind.
    std::mem::forget(arg);
    assert!(
        res.is_err(),
        "borrowed arg Drop panic must propagate as panic across FFI client"
    );
    assert_eq!(
        DROP_PANIC_RET_LIVE.load(Ordering::SeqCst),
        0,
        "return value must be dropped instead of leaked when borrowed arg Drop panics"
    );
}
