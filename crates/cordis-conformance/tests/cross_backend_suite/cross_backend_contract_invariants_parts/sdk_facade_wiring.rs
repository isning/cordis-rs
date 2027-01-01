//! End-to-end SDK facade wiring:
//! - `sdk::Context::{on_portable, on_archived, on_wire_prefix, waterfall_portable}`
//! - `sdk::Context::provide_dynamic_portable`
//! - `#[cordis_service(portable = true)]` returning `CordisStreamRx<Vec<u8>>`
//!   directly across the portable wire lane + zero-copy `recv_archived`.

use crate::harness;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use cordis_backend_native::install_native_bridge;
use cordis_core::Context as CoreContext;
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::core_bridge::{CallPortableRequest, NativeBridgeService};
use cordis_plugin_abi::v1::{AbiOutcome, CodecMask, ContractFingerprint, WireCodec};
use cordis_plugin_sdk::{
    Context as SdkContext, CordisStreamRx, PluginError, PluginResult, cordis_service,
};

use super::BackpressureStreamFeed;

/// Direct stream-returning portable contract for SDK facade test.
#[cordis_service(name = "contract.portable.direct_stream", portable = true)]
pub trait DirectPortableStreamFeed: Send + Sync + 'static {
    /// Opens a credit-controlled byte stream of `count` frames.
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>>;
}

#[derive(Clone)]
struct DirectPortableStreamFeedImpl {
    inner: BackpressureStreamFeed,
}

impl DirectPortableStreamFeed for DirectPortableStreamFeedImpl {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>> {
        self.inner.open_and_pump(count).await
    }
}

/// Dynamic echo contract consumed via typed SDK service proxy.
#[cordis_service(name = "contract.dynamic.echo", portable = true)]
pub trait DynamicEchoContract: Send + Sync + 'static {
    /// Echoes `msg` prefixed by the dynamic portable handler.
    async fn echo(&self, msg: String) -> PluginResult<String>;
}

crate::harness::cordis_test!(
    async fn sdk_context_portable_events_dynamic_service_and_direct_stream_return() {
        let root = CoreContext::new();
        let _bridge_reg = install_native_bridge(&root).expect("install native bridge");

        let child_slot = Arc::new(parking_lot::Mutex::new(None::<CoreContext>));
        let slot_in_apply = Arc::clone(&child_slot);
        let fiber = root
            .spawn(super::ClosurePlugin::prepared(
                "sdk.facade.plugin",
                move |ctx| {
                    *slot_in_apply.lock() = Some(ctx);
                    async { Ok(()) }
                },
            ))
            .await
            .expect("spawn sdk facade plugin fiber");
        let plugin_core = child_slot
            .lock()
            .take()
            .expect("captured plugin CoreContext");
        let sdk_ctx = SdkContext::from_core(plugin_core.clone());

        let portable_seen = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let archived_seen = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let prefix_seen = Arc::new(parking_lot::Mutex::new(Vec::<(String, WireCodec)>::new()));

        let p_seen = Arc::clone(&portable_seen);
        let sub_p = sdk_ctx
            .on_portable::<String, _, _>("sdk.demo/ping", CodecMask::ALL, move |val| {
                let p_seen = Arc::clone(&p_seen);
                async move {
                    p_seen.lock().push(val);
                    Ok(())
                }
            })
            .expect("on_portable");

        let a_seen = Arc::clone(&archived_seen);
        let sub_a = sdk_ctx
            .on_archived::<String, _, _>("sdk.demo/ping", move |view| {
                let a_seen = Arc::clone(&a_seen);
                async move {
                    a_seen.lock().push(view.as_str().to_owned());
                    Ok(())
                }
            })
            .expect("on_archived");

        let x_seen = Arc::clone(&prefix_seen);
        let sub_x = sdk_ctx
            .on_wire_prefix(
                "sdk.demo/",
                CodecMask::ALL,
                move |name, codec, _payload, _origin| {
                    let x_seen = Arc::clone(&x_seen);
                    async move {
                        x_seen.lock().push((name, codec));
                        Ok(())
                    }
                },
            )
            .expect("on_wire_prefix");

        sdk_ctx
            .emit_portable(
                "sdk.demo/ping",
                cordis_plugin_sdk::Routing::Unscoped,
                &"hello-zero-copy".to_owned(),
                CodecMask::ALL,
            )
            .await
            .expect("emit_portable");

        assert_eq!(*portable_seen.lock(), vec!["hello-zero-copy".to_owned()]);
        assert_eq!(*archived_seen.lock(), vec!["hello-zero-copy".to_owned()]);
        assert_eq!(
            *prefix_seen.lock(),
            vec![("sdk.demo/ping".to_owned(), WireCodec::Rkyv)]
        );

        let wf_out = sdk_ctx
            .waterfall_portable(
                "sdk.demo/waterfall",
                cordis_plugin_sdk::Routing::Unscoped,
                &42u64,
                CodecMask::ALL,
            )
            .await
            .expect("waterfall_portable");
        assert_eq!(wf_out, 42u64);

        let dyn_handle = sdk_ctx
            .provide_dynamic_portable(
                "contract.dynamic.echo",
                CodecMask::ALL,
                |method, codec, payload| async move {
                    assert_eq!(method, "echo");
                    let (msg,): (String,) = cordis_plugin_sdk::decode_portable(codec, &payload)?;
                    let wire = cordis_plugin_sdk::WireResult::<String, PluginError>::Ok(format!(
                        "dyn:{msg}"
                    ));
                    cordis_plugin_sdk::encode_portable(codec, &wire)
                },
            )
            .expect("provide_dynamic_portable");

        let echo_proxy: Arc<DynamicEchoContractService> = sdk_ctx
            .service::<DynamicEchoContractService>()
            .expect("resolve dynamic portable service via typed proxy");
        let echoed = echo_proxy.echo("ping".to_owned()).await.expect("echo call");
        assert_eq!(echoed, "dyn:ping");
        dyn_handle.remove().expect("unpublish dynamic service");

        let sent_count = Arc::new(AtomicUsize::new(0));
        let feed_impl = DirectPortableStreamFeedImpl {
            inner: BackpressureStreamFeed {
                ctx: sdk_ctx.clone(),
                initial_credit: NonZeroU32::new(4).unwrap(),
                sent_count: Arc::clone(&sent_count),
                keep_open_until_restart: false,
            },
        };
        let pub_feed = sdk_ctx
            .provide(DirectPortableStreamFeedService::new(feed_impl))
            .expect("provide DirectPortableStreamFeedService");

        let bridge = root
            .try_service::<NativeBridgeService>()
            .expect("NativeBridgeService installed");
        struct ForcedPortableTransport {
            core_ctx: CoreContext,
            bridge: Arc<NativeBridgeService>,
        }
        impl cordis_plugin_sdk::PortableTransport for ForcedPortableTransport {
            fn negotiate_codec(
                &self,
                service: &str,
                _fp: ContractFingerprint,
            ) -> PluginResult<WireCodec> {
                let mask = self
                    .bridge
                    .ops()
                    .portable_service_codec_mask(&self.core_ctx, service)
                    .map_err(PluginError::from)?;
                cordis_plugin_sdk::select_event_codec(CodecMask::ALL, mask)
                    .ok_or_else(|| PluginError::new("no mutually supported codec"))
            }
            fn invoke_raw_async(
                &self,
                service: &str,
                fp: ContractFingerprint,
                codec: WireCodec,
                method: &str,
                payload: AbiBytes,
            ) -> cordis_plugin_sdk::BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>>
            {
                let fut = self.bridge.ops().call_portable(
                    &self.core_ctx,
                    CallPortableRequest {
                        name: service,
                        contract_fingerprint: Some(fp),
                        codec,
                        method,
                        payload,
                    },
                );
                Box::pin(async move {
                    match fut.await {
                        AbiOutcome::Ok(env) => Ok((env.codec, env.payload)),
                        AbiOutcome::Err(e) => Err(PluginError::from(e)),
                        AbiOutcome::Panicked(d) => Err(PluginError::new(d.as_str())),
                    }
                })
            }
            fn host_context(&self) -> Option<SdkContext> {
                Some(SdkContext::from_core(self.core_ctx.clone()))
            }
        }

        let portable_proxy =
            <DirectPortableStreamFeedService as cordis_plugin_sdk::CordisService>::from_portable(
                Arc::new(ForcedPortableTransport {
                    core_ctx: plugin_core,
                    bridge: Arc::clone(&bridge),
                }),
            );
        let rx = portable_proxy
            .expect("portable proxy")
            .subscribe(3)
            .await
            .expect("portable direct CordisStreamRx call");
        let view0 = rx
            .recv_archived()
            .await
            .expect("recv_archived 0")
            .expect("item 0");
        assert_eq!(view0.as_slice(), b"chunk-0");
        let item1 = rx.recv().await.expect("recv 1").expect("item 1");
        assert_eq!(item1, b"chunk-1");
        let item2 = rx.recv().await.expect("recv 2").expect("item 2");
        assert_eq!(item2, b"chunk-2");
        assert!(rx.recv().await.expect("eof").is_none());

        drop(rx);
        pub_feed.remove().expect("remove feed publication");
        sub_x.unsubscribe().expect("unsubscribe prefix");
        sub_a.unsubscribe().expect("unsubscribe archived");
        sub_p.unsubscribe().expect("unsubscribe portable");
        drop(sdk_ctx);
        fiber
            .dispose()
            .await
            .expect("dispose sdk facade plugin fiber");
    }
);
