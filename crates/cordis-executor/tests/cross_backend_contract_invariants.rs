//! Cross-backend contract invariants:
//! - Two-runtime in-memory pipe bridge (`BridgeExport` + `BridgeImport`)
//!   with dynamic portable service forwarding, prefix wire events,
//!   `BridgedPublicationHandle::remove`, and `origin_tag` echo-loop prevention.
//! - Submodules under `cross_backend_contract_invariants_parts/` cover Wasm
//!   context-handle routing, cross-ABI credit-controlled streams, Wasm
//!   pooling hibernation cycles, and end-to-end SDK facade wiring.

#![cfg(feature = "experimental-foreign")]

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

#[path = "cross_backend_contract_invariants_parts/wasm_context_routing.rs"]
mod wasm_context_routing;

#[path = "cross_backend_contract_invariants_parts/cross_abi_streams.rs"]
mod cross_abi_streams;

#[path = "cross_backend_contract_invariants_parts/wasm_pooling_hibernation.rs"]
mod wasm_pooling_hibernation;

#[path = "cross_backend_contract_invariants_parts/sdk_facade_wiring.rs"]
mod sdk_facade_wiring;

use std::borrow::Cow;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cordis_core::event::{
    ListenerOptions, OpaqueWirePayload, Routing as CoreRouting, WireCodecMask,
};
use cordis_core::service::PortableContract;
use cordis_core::{Context as CoreContext, Plugin, PreparedPlugin};
use cordis_executor::{
    ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor, install_native_bridge,
};
use cordis_plugin_abi::bytes::{AbiBytes, AbiStr};
use cordis_plugin_abi::core_bridge::{
    BridgedPublicationHandle, NativeBridgeService, PortableLaneSpec, ProvideServiceRequest,
};
use cordis_plugin_abi::future::AbiFuture;
use cordis_plugin_abi::stabby_v1::{AbiEnvelope, AbiOwnedPtr};
use cordis_plugin_abi::v1::{AbiOutcome, CodecMask, WireCodec};
use cordis_plugin_sdk::portable_codec::{WireResult, decode_portable, encode_portable};
use cordis_plugin_sdk::{
    Context as SdkContext, CordisStreamRx, PluginError, PluginResult, cordis_service,
};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

pub(crate) fn standard_test_authority(
    plugin_id: &str,
    extra_allow: &[&str],
) -> Arc<cordis_permissions::PluginAuthority> {
    let allow: std::collections::BTreeSet<String> = ["event:query", "event:waterfall"]
        .into_iter()
        .chain(extra_allow.iter().copied())
        .map(str::to_owned)
        .collect();
    let policy = cordis_permissions::PermissionPolicyConfig {
        preset: cordis_permissions::PermissionPreset::Standard,
        allow,
        ..Default::default()
    };
    let grant = cordis_permissions::PermissionGrant::compile(
        plugin_id,
        &cordis_plugin_abi::v1::PermissionEntitlements::default(),
        None,
        &policy,
        None,
    )
    .expect("compile standard test grant");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

pub(crate) fn default_portable_contract(service_name: &str) -> PortableContract {
    PortableContract::new(
        "cordis.portable",
        "codec-v1",
        service_name,
        "1.0.0",
        [0u8; 32],
    )
    .expect("valid default portable contract")
}

#[derive(Clone, Default)]
struct HostBridgeExecutor;

struct HostBridgeInstance {
    slot: Arc<Mutex<Option<ForeignContext>>>,
}

impl ForeignInstance for HostBridgeInstance {
    type Error = std::convert::Infallible;

    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_executor::ExecutorFuture<'a, Result<(), Self::Error>> {
        let slot = Arc::clone(&self.slot);
        Box::pin(async move {
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant(),
                )
                .unwrap();
            *slot.lock() = Some(context);
            Ok(())
        })
    }

    fn close(self) -> cordis_executor::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
struct CaptureContextDef(Arc<Mutex<Option<ForeignContext>>>);

impl PluginExecutor for HostBridgeExecutor {
    type Config = CaptureContextDef;
    type Definition = CaptureContextDef;
    type Instance = HostBridgeInstance;
    type Error = std::convert::Infallible;

    fn prepare(&self, config: Self::Config) -> Result<Self::Definition, Self::Error> {
        Ok(config)
    }

    fn instantiate<'a>(
        &'a self,
        definition: Self::Definition,
    ) -> cordis_executor::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        Box::pin(async move { Ok(HostBridgeInstance { slot: definition.0 }) })
    }
}

pub(crate) async fn capture_foreign_context(
    root: &CoreContext,
) -> (cordis_core::FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new("contract-host-bridge", Arc::new(HostBridgeExecutor));
    let input = plugin
        .prepare(CaptureContextDef(Arc::clone(&slot)))
        .unwrap();
    let prepared = PreparedPlugin::from_input(plugin, input);
    let fiber = root.spawn(prepared).await.expect("spawn host bridge");
    let fctx = slot.lock().take().expect("captured ForeignContext");
    (fiber, fctx)
}

type BoxApplyFuture = Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send>>;

pub(crate) struct ClosurePlugin {
    name: &'static str,
    apply_fn: Arc<dyn Fn(CoreContext) -> BoxApplyFuture + Send + Sync>,
}

impl ClosurePlugin {
    pub(crate) fn prepared<F, Fut>(name: &'static str, f: F) -> PreparedPlugin
    where
        F: Fn(CoreContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), PluginError>> + Send + 'static,
    {
        let plugin = Self {
            name,
            apply_fn: Arc::new(move |ctx| Box::pin(f(ctx))),
        };
        PreparedPlugin::from_input(plugin, ())
    }
}

impl Plugin for ClosurePlugin {
    type Config = ();
    type Input = ();
    type PrepareError = std::convert::Infallible;
    type ApplyError = PluginError;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(self.name)
    }

    fn prepare(&self, _config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: CoreContext,
        _input: &Self::Input,
    ) -> impl Future<Output = Result<(), Self::ApplyError>> + Send {
        (self.apply_fn)(ctx)
    }
}

type DynamicPortableHandler = Arc<
    dyn Fn(
            WireCodec,
            String,
            AbiBytes,
        ) -> Pin<Box<dyn Future<Output = PluginResult<AbiBytes>> + Send>>
        + Send
        + Sync,
>;

pub(crate) fn provide_dynamic_portable<F, Fut>(
    core_ctx: &CoreContext,
    service_name: &str,
    codec_mask: CodecMask,
    handler: F,
) -> BridgedPublicationHandle
where
    F: Fn(WireCodec, String, AbiBytes) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = PluginResult<AbiBytes>> + Send + 'static,
{
    struct DynState {
        handler: DynamicPortableHandler,
    }

    extern "C" fn trampoline(
        state: *mut core::ffi::c_void,
        method: AbiStr,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> AbiFuture<AbiEnvelope> {
        let st = unsafe { &*(state as *const DynState) };
        let fut = (st.handler)(codec, method.as_str().to_owned(), payload);
        AbiFuture::new(async move {
            match fut.await {
                Ok(bytes) => AbiOutcome::Ok(AbiEnvelope::new(codec, bytes)),
                Err(err) => AbiOutcome::Err(err.to_abi_error()),
            }
        })
    }

    let bridge = core_ctx
        .try_service::<NativeBridgeService>()
        .expect("NativeBridgeService installed");
    let req = ProvideServiceRequest {
        name: service_name.to_owned(),
        static_native: None,
        native_abi: None,
        portable: Some(PortableLaneSpec {
            contract_fingerprint: None,
            codec_mask,
            state: AbiOwnedPtr::new(DynState {
                handler: Arc::new(move |codec, method, payload| {
                    Box::pin(handler(codec, method, payload))
                }),
            }),
            dispatch: trampoline,
        }),
    };
    bridge
        .ops()
        .provide_service(core_ctx, req)
        .expect("provide dynamic portable service")
}

pub(crate) async fn emit_wire_tagged(
    core_ctx: &CoreContext,
    event_name: &str,
    codec: WireCodec,
    payload: Vec<u8>,
    origin_tag: Option<u64>,
) {
    let bridge = core_ctx
        .try_service::<NativeBridgeService>()
        .expect("NativeBridgeService installed");
    match bridge
        .ops()
        .emit_event(
            core_ctx,
            event_name,
            CoreRouting::Unscoped,
            codec,
            AbiBytes::from_vec(payload),
            origin_tag,
        )
        .await
    {
        AbiOutcome::Ok(()) => {}
        AbiOutcome::Err(e) => panic!("emit_event `{event_name}` failed: {}", e.message.as_str()),
        AbiOutcome::Panicked(d) => panic!("emit_event `{event_name}` panicked: {}", d.as_str()),
    }
}

pub(crate) fn on_wire_prefix_tagged<F, Fut>(core_ctx: &CoreContext, prefix: &str, handler: F)
where
    F: Fn(String, WireCodec, Vec<u8>, Option<u64>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), PluginError>> + Send + 'static,
{
    let handler = Arc::new(handler);
    core_ctx
        .on_wire_prefix_with(
            prefix,
            WireCodecMask::from(CodecMask::ALL),
            move |_ctx, name: &str, payload: OpaqueWirePayload| {
                let handler = Arc::clone(&handler);
                let name = name.to_owned();
                let codec_res = WireCodec::try_from(payload.codec);
                let bytes = payload.bytes.as_slice().to_vec();
                let origin = payload.origin_tag;
                async move {
                    let codec = codec_res.map_err(PluginError::from)?;
                    handler(name, codec, bytes, origin).await?;
                    Ok::<Option<OpaqueWirePayload>, PluginError>(None)
                }
            },
            ListenerOptions::default(),
        )
        .expect("register prefix wire listener");
}

#[derive(Clone)]
pub(crate) struct BackpressureStreamFeed {
    pub(crate) ctx: SdkContext,
    pub(crate) initial_credit: NonZeroU32,
    pub(crate) sent_count: Arc<AtomicUsize>,
    pub(crate) keep_open_until_restart: bool,
}

impl BackpressureStreamFeed {
    pub(crate) async fn open_and_pump(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>> {
        let (tx, rx) = self.ctx.open_stream::<Vec<u8>>(self.initial_credit)?;
        let sent_count = Arc::clone(&self.sent_count);
        let keep_open = self.keep_open_until_restart;
        let _ = self.ctx.spawn_task(async move {
            for idx in 0..count {
                let payload = format!("chunk-{idx}").into_bytes();
                if tx.send(payload).await.is_err() {
                    return;
                }
                sent_count.fetch_add(1, Ordering::SeqCst);
            }
            if keep_open {
                let _keep = tx;
                std::future::pending::<()>().await;
            } else {
                let _ = tx.close();
            }
        });
        Ok(rx)
    }
}

/// Bridged calculator contract used by the two-runtime pipe test.
#[cordis_service(name = "bridge.calc", portable = true)]
pub trait BridgeCalc: Send + Sync + 'static {
    /// Adds two signed 32-bit integers across the bridged runtime pipe.
    async fn add(&self, a: i32, b: i32) -> PluginResult<i32>;
}

#[derive(Clone)]
struct BridgeCalcImpl;

impl BridgeCalc for BridgeCalcImpl {
    async fn add(&self, a: i32, b: i32) -> PluginResult<i32> {
        Ok(a + b)
    }
}

struct WireEventFrame {
    name: String,
    codec: WireCodec,
    payload: Vec<u8>,
}

struct WireRpcFrame {
    method: String,
    codec: WireCodec,
    payload: AbiBytes,
    reply: oneshot::Sender<PluginResult<AbiBytes>>,
}

const ORIGIN_FROM_A: u64 = 0xA001;
const ORIGIN_FROM_B: u64 = 0xB002;

fn mount_bridge_export(
    core_ctx: &CoreContext,
    sdk_ctx: &SdkContext,
    ignore_origin: u64,
    event_tx: mpsc::UnboundedSender<WireEventFrame>,
    rpc_rx: Option<mpsc::UnboundedReceiver<WireRpcFrame>>,
) {
    on_wire_prefix_tagged(core_ctx, "ns/", move |name, codec, payload, origin_tag| {
        let event_tx = event_tx.clone();
        async move {
            if origin_tag == Some(ignore_origin) {
                return Ok(());
            }
            let _ = event_tx.send(WireEventFrame {
                name,
                codec,
                payload,
            });
            Ok(())
        }
    });

    if let Some(mut rx) = rpc_rx {
        let ctx_clone = sdk_ctx.clone();
        let _ = sdk_ctx.spawn_task(async move {
            while let Some(req) = rx.recv().await {
                let res = match ctx_clone.service::<BridgeCalcService>() {
                    Ok(svc) => {
                        if req.method == "add" {
                            match decode_portable::<(i32, i32)>(req.codec, &req.payload) {
                                Ok((a, b)) => {
                                    let wire = match svc.add(a, b).await {
                                        Ok(v) => WireResult::Ok(v),
                                        Err(e) => WireResult::Err(e),
                                    };
                                    encode_portable(req.codec, &wire)
                                }
                                Err(err) => Err(err),
                            }
                        } else {
                            Err(PluginError::with_code("bridge/method", "unknown method"))
                        }
                    }
                    Err(err) => Err(PluginError::with_code("bridge/service", err.to_string())),
                };
                let _ = req.reply.send(res);
            }
        });
    }
}

fn mount_bridge_import(
    core_ctx: &CoreContext,
    sdk_ctx: &SdkContext,
    stamp_origin: u64,
    mut event_rx: mpsc::UnboundedReceiver<WireEventFrame>,
    rpc_tx: Option<mpsc::UnboundedSender<WireRpcFrame>>,
) -> Option<BridgedPublicationHandle> {
    let core_ev = core_ctx.clone();
    let _ = sdk_ctx.spawn_task(async move {
        while let Some(frame) = event_rx.recv().await {
            emit_wire_tagged(
                &core_ev,
                &frame.name,
                frame.codec,
                frame.payload,
                Some(stamp_origin),
            )
            .await;
        }
    });

    rpc_tx.map(|rpc_tx| {
        provide_dynamic_portable(
            core_ctx,
            "bridge.calc",
            CodecMask::ALL,
            move |codec, method, payload| {
                let rpc_tx = rpc_tx.clone();
                async move {
                    let (reply_tx, reply_rx) = oneshot::channel();
                    rpc_tx
                        .send(WireRpcFrame {
                            method,
                            codec,
                            payload,
                            reply: reply_tx,
                        })
                        .map_err(|_| PluginError::with_code("bridge/closed", "rpc pipe closed"))?;
                    reply_rx
                        .await
                        .map_err(|_| PluginError::with_code("bridge/closed", "rpc reply dropped"))?
                }
            },
        )
    })
}

cordis_test!(
    async fn two_runtime_bridge_service_events_and_origin_tag_loop_guard() {
        let runtime_a = CoreContext::new();
        let runtime_b = CoreContext::new();
        let _bridge_a = install_native_bridge(&runtime_a).expect("install bridge A");
        let _bridge_b = install_native_bridge(&runtime_b).expect("install bridge B");

        let (ev_a_to_b_tx, ev_a_to_b_rx) = mpsc::unbounded_channel();
        let (ev_b_to_a_tx, ev_b_to_a_rx) = mpsc::unbounded_channel();
        let (rpc_b_to_a_tx, rpc_b_to_a_rx) = mpsc::unbounded_channel();

        let a_observed = Arc::new(Mutex::new(Vec::<String>::new()));
        let b_observed = Arc::new(Mutex::new(Vec::<String>::new()));

        let fiber_a = runtime_a
            .spawn(ClosurePlugin::prepared("bridge.runtime-a", {
                let a_observed = Arc::clone(&a_observed);
                let ev_a_to_b_tx = ev_a_to_b_tx.clone();
                let ev_b_to_a_rx = Arc::new(Mutex::new(Some(ev_b_to_a_rx)));
                let rpc_b_to_a_rx = Arc::new(Mutex::new(Some(rpc_b_to_a_rx)));
                move |core_ctx: CoreContext| {
                    let a_observed = Arc::clone(&a_observed);
                    let ev_a_to_b_tx = ev_a_to_b_tx.clone();
                    let ev_b_to_a_rx = Arc::clone(&ev_b_to_a_rx);
                    let rpc_b_to_a_rx = Arc::clone(&rpc_b_to_a_rx);
                    async move {
                        let ctx = SdkContext::from_core(core_ctx.clone());
                        let _pub = ctx
                            .provide(BridgeCalcService::new(BridgeCalcImpl))
                            .expect("provide BridgeCalc on A");
                        on_wire_prefix_tagged(
                            &core_ctx,
                            "ns/",
                            move |name, _codec, _payload, _origin| {
                                let a_observed = Arc::clone(&a_observed);
                                async move {
                                    a_observed.lock().push(name);
                                    Ok(())
                                }
                            },
                        );
                        mount_bridge_export(
                            &core_ctx,
                            &ctx,
                            ORIGIN_FROM_B,
                            ev_a_to_b_tx,
                            rpc_b_to_a_rx.lock().take(),
                        );
                        if let Some(rx) = ev_b_to_a_rx.lock().take() {
                            mount_bridge_import(&core_ctx, &ctx, ORIGIN_FROM_B, rx, None);
                        }
                        Ok(())
                    }
                }
            }))
            .await
            .expect("spawn runtime A");

        let dyn_pub_slot = Arc::new(Mutex::new(None::<BridgedPublicationHandle>));
        let fiber_b = runtime_b
            .spawn(ClosurePlugin::prepared("bridge.runtime-b", {
                let b_observed = Arc::clone(&b_observed);
                let ev_b_to_a_tx = ev_b_to_a_tx.clone();
                let ev_a_to_b_rx = Arc::new(Mutex::new(Some(ev_a_to_b_rx)));
                let rpc_b_to_a_tx = rpc_b_to_a_tx.clone();
                let dyn_pub_slot = Arc::clone(&dyn_pub_slot);
                move |core_ctx: CoreContext| {
                    let b_observed = Arc::clone(&b_observed);
                    let ev_b_to_a_tx = ev_b_to_a_tx.clone();
                    let ev_a_to_b_rx = Arc::clone(&ev_a_to_b_rx);
                    let rpc_b_to_a_tx = rpc_b_to_a_tx.clone();
                    let dyn_pub_slot = Arc::clone(&dyn_pub_slot);
                    async move {
                        let ctx = SdkContext::from_core(core_ctx.clone());
                        on_wire_prefix_tagged(
                            &core_ctx,
                            "ns/",
                            move |name, _codec, _payload, _origin| {
                                let b_observed = Arc::clone(&b_observed);
                                async move {
                                    b_observed.lock().push(name);
                                    Ok(())
                                }
                            },
                        );
                        mount_bridge_export(&core_ctx, &ctx, ORIGIN_FROM_A, ev_b_to_a_tx, None);
                        if let Some(rx) = ev_a_to_b_rx.lock().take() {
                            *dyn_pub_slot.lock() = mount_bridge_import(
                                &core_ctx,
                                &ctx,
                                ORIGIN_FROM_A,
                                rx,
                                Some(rpc_b_to_a_tx),
                            );
                        }
                        Ok(())
                    }
                }
            }))
            .await
            .expect("spawn runtime B");

        let ctx_b = SdkContext::from_core(runtime_b.clone());

        let calc_b = ctx_b
            .service::<BridgeCalcService>()
            .expect("resolve bridged BridgeCalcService on B");
        assert_eq!(calc_b.add(19, 23).await.expect("add(19, 23)"), 42);

        emit_wire_tagged(
            &runtime_a,
            "ns/alpha",
            WireCodec::Json,
            br#"{"v":1}"#.to_vec(),
            None,
        )
        .await;

        emit_wire_tagged(
            &runtime_b,
            "ns/beta",
            WireCodec::Json,
            br#"{"v":2}"#.to_vec(),
            None,
        )
        .await;

        tokio::time::sleep(Duration::from_millis(80)).await;

        let mut obs_a = a_observed.lock().clone();
        let mut obs_b = b_observed.lock().clone();
        obs_a.sort();
        obs_b.sort();
        assert_eq!(
            obs_a,
            vec!["ns/alpha".to_string(), "ns/beta".to_string()],
            "Runtime A must observe ns/alpha and ns/beta exactly once with zero echo loop"
        );
        assert_eq!(
            obs_b,
            vec!["ns/alpha".to_string(), "ns/beta".to_string()],
            "Runtime B must observe ns/alpha and ns/beta exactly once with zero echo loop"
        );

        let dyn_pub = dyn_pub_slot
            .lock()
            .take()
            .expect("captured BridgedPublicationHandle");
        dyn_pub
            .remove()
            .expect("remove dynamic portable bridge.calc");
        assert!(
            ctx_b.service::<BridgeCalcService>().is_err(),
            "BridgedPublicationHandle::remove must withdraw bridge.calc from Runtime B"
        );

        fiber_b.dispose().await.expect("dispose runtime B");
        fiber_a.dispose().await.expect("dispose runtime A");
    }
);
