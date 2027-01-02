//! Credit-flow-controlled `CordisStreamTx`/`CordisStreamRx` across Static -> Static,
//! Static -> Portable/Wire (`HostStreamRegistry` / `NativeBridgeService`), and
//! Wasm Component `stream-open`/`stream-tx`/`stream-rx`, plus deterministic
//! termination (`streams == 0`) on provider `Fiber::restart()`.

use crate::harness;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cordis_backend_native::install_native_bridge;
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::Context as CoreContext;
use cordis_core::service::ServiceName;
use cordis_foreign::{CodecId, CodecSet, bind_codec_service};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::core_bridge::{NativeBridgeService, WireStreamRxOps};
use cordis_plugin_abi::future::AbiFuture;
use cordis_plugin_abi::stabby_v1::AbiEnvelope;
use cordis_plugin_abi::v1::{AbiError, AbiOutcome, WireCodec};
use cordis_plugin_sdk::portable_codec::{WireResult, decode_portable, encode_portable};
use cordis_plugin_sdk::{
    AbiStreamRxHandle, Context as SdkContext, CordisStreamRx, PluginError, PluginResult,
    cordis_service,
};

use super::{
    BackpressureStreamFeed, ClosurePlugin, capture_foreign_context, default_portable_contract,
    standard_test_authority,
};

/// Native static stream feed contract.
#[cordis_service(name = "contract.stream.feed")]
pub trait StreamFeed: Send + Sync + 'static {
    /// Subscribes to `count` sequential byte chunks.
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>>;
}

impl StreamFeed for BackpressureStreamFeed {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>> {
        self.open_and_pump(count).await
    }
}

struct BridgedVecStreamRx {
    rx: Arc<CordisStreamRx<Vec<u8>>>,
}

impl WireStreamRxOps for BridgedVecStreamRx {
    fn recv_wire(
        &self,
        preferred_codec: WireCodec,
    ) -> AbiFuture<cordis_plugin_abi::stabby_v1::stabby::option::Option<AbiEnvelope>> {
        let rx = Arc::clone(&self.rx);
        AbiFuture::new(async move {
            match rx.recv().await {
                Ok(Some(bytes)) => match encode_portable(preferred_codec, &bytes) {
                    Ok(encoded) => {
                        AbiOutcome::Ok(cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                            AbiEnvelope::new(preferred_codec, encoded),
                        ))
                    }
                    Err(e) => AbiOutcome::Err(e.to_abi_error()),
                },
                Ok(None) => {
                    AbiOutcome::Ok(cordis_plugin_abi::stabby_v1::stabby::option::Option::None())
                }
                Err(e) => AbiOutcome::Err(e.to_abi_error()),
            }
        })
    }

    fn grant(&self, credit: u32) -> Result<(), AbiError> {
        let nz =
            NonZeroU32::new(credit).ok_or_else(|| AbiError::invalid_arg("credit must be > 0"))?;
        self.rx.grant(nz).map_err(|e| e.to_abi_error())
    }

    fn close(&self) -> Result<(), AbiError> {
        Ok(())
    }
}

/// Portable wire stream feed returning an [`AbiStreamRxHandle`].
#[cordis_service(name = "contract.portable.feed", portable = true)]
pub trait PortableStreamFeed: Send + Sync + 'static {
    /// Registers and returns an ABI stream receiver handle for `count` chunks.
    async fn subscribe(&self, count: u32) -> PluginResult<AbiStreamRxHandle>;
}

#[derive(Clone)]
struct PortableStreamFeedImpl {
    core_ctx: CoreContext,
    inner: BackpressureStreamFeed,
}

impl PortableStreamFeed for PortableStreamFeedImpl {
    async fn subscribe(&self, count: u32) -> PluginResult<AbiStreamRxHandle> {
        let rx = self.inner.subscribe(count).await?;
        let bridge = self
            .core_ctx
            .try_service::<NativeBridgeService>()
            .map_err(|e| PluginError::new(e.to_string()))?;
        let handle = bridge
            .ops()
            .register_native_stream_rx(
                &self.core_ctx,
                Arc::new(BridgedVecStreamRx { rx: Arc::new(rx) }),
                WireCodec::Json,
            )
            .map_err(PluginError::from)?;
        Ok(AbiStreamRxHandle::new(handle, WireCodec::Json))
    }
}

/// Wasm Component stream feed returning collected chunks.
#[cordis_service(name = "portable.wasm.feed", portable = true)]
pub trait WasmStreamFeed: Send + Sync + 'static {
    /// Runs an in-guest Wasm stream roundtrip and returns collected items.
    async fn subscribe(&self, count: u32) -> PluginResult<Vec<String>>;
}

fn build_wasm_stream_provider_component() -> Vec<u8> {
    let wat_src = r#"
(component
  (import "cordis:plugin/types@0.4.0" (instance $types
    (type $d-codec (enum "json" "cbor" "rkyv" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-status-code (enum
      "ok" "invalid-arg" "not-found" "permission-denied" "timeout" "cancelled"
      "backpressure-full" "quota-exceeded" "draining" "internal" "abi-mismatch"
      "unavailable" "codec-unsupported" "polled-after-completion" "codec-changed"
    ))
    (export "status-code" (type $i-status-code (eq $d-status-code)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record
      (field "codec" $i-codec)
      (field "event-name" string)
      (field "payload" (list u8))
      (field "origin-tag" (option u64))
    ))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-portable-service-entry (record
      (field "name" string)
      (field "codecs" (list $i-codec))
      (field "contract-fingerprint" (option u64))
    ))
    (export "portable-service-entry" (type $i-portable-service-entry (eq $d-portable-service-entry)))
    (type $d-stream-frame (record (field "codec" $i-codec) (field "payload" (list u8))))
    (export "stream-frame" (type $i-stream-frame (eq $d-stream-frame)))
    (type $d-plugin-error (record (field "status" $i-status-code) (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "inject" (list string))
      (field "permissions-json" (option string))
      (field "locales" (option string))
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "portable-service-entry" (type $t-portable-service-entry))
  (alias export $types "stream-frame" (type $t-stream-frame))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.4.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "stream-frame" (type $h-stream-frame (eq $t-stream-frame)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))

    (export "registration" (type $h-reg (sub resource)))
    (export "stream-tx" (type $h-tx (sub resource)))
    (export "stream-rx" (type $h-rx (sub resource)))
    (export "context" (type $h-ctx (sub resource)))

    (type $d-stream-pair (record (field "tx" (own $h-tx)) (field "rx" (own $h-rx))))
    (export "stream-pair" (type $h-stream-pair (eq $d-stream-pair)))

    (export "[method]context.provide-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" (option u64))
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
    (export "[method]context.stream-open" (func
      (param "self" (borrow $h-ctx))
      (param "initial-credit" u32)
      (result (result $h-stream-pair (error $h-plugin-error)))
    ))
    (export "[method]stream-tx.send" (func
      (param "self" (borrow $h-tx))
      (param "codec" $h-codec)
      (param "payload" (list u8))
      (result (result (error $h-plugin-error)))
    ))
    (export "[method]stream-tx.close" (func
      (param "self" (borrow $h-tx))
      (result (result (error $h-plugin-error)))
    ))
    (export "[method]stream-rx.recv" (func
      (param "self" (borrow $h-rx))
      (result (result (option $h-stream-frame) (error $h-plugin-error)))
    ))
    (export "[method]stream-rx.close" (func
      (param "self" (borrow $h-rx))
      (result (result (error $h-plugin-error)))
    ))
  ))

  (alias export $host "context" (type $t-ctx))
  (alias export $host "stream-tx" (type $t-tx))
  (alias export $host "stream-rx" (type $t-rx))

  (core module $mem_mod
    (memory (export "memory") 2)
    (global $bump (mut i32) (i32.const 8192))
    (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
      (local $ptr i32)
      (local.set $ptr (i32.and (i32.add (global.get $bump) (i32.const 7)) (i32.const -8)))
      (global.set $bump (i32.add (local.get $ptr) (local.get 3)))
      (local.get $ptr)
    )
  )
  (core instance $mem_inst (instantiate $mem_mod))
  (alias core export $mem_inst "memory" (core memory $mem))
  (alias core export $mem_inst "cabi_realloc" (core func $realloc))

  (alias export $host "[method]context.provide-service" (func $f_provide))
  (alias export $host "[method]context.stream-open" (func $f_sopen))
  (alias export $host "[method]stream-tx.send" (func $f_ssend))
  (alias export $host "[method]stream-tx.close" (func $f_tx_close))
  (alias export $host "[method]stream-rx.recv" (func $f_srecv))
  (alias export $host "[method]stream-rx.close" (func $f_rx_close))

  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_sopen (canon lower (func $f_sopen) (memory $mem) (realloc $realloc)))
  (core func $c_ssend (canon lower (func $f_ssend) (memory $mem) (realloc $realloc)))
  (core func $c_tx_close (canon lower (func $f_tx_close) (memory $mem) (realloc $realloc)))
  (core func $c_srecv (canon lower (func $f_srecv) (memory $mem) (realloc $realloc)))
  (core func $c_rx_close (canon lower (func $f_rx_close) (memory $mem) (realloc $realloc)))
  (core func $c_drop_tx (canon resource.drop $t-tx))
  (core func $c_drop_rx (canon resource.drop $t-rx))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide-service" (func $provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "stream-open" (func $stream-open (param i32 i32 i32)))
    (import "host" "stream-send" (func $stream-send (param i32 i32 i32 i32 i32)))
    (import "host" "tx-close" (func $tx-close (param i32 i32)))
    (import "host" "stream-recv" (func $stream-recv (param i32 i32)))
    (import "host" "rx-close" (func $rx-close (param i32 i32)))
    (import "host" "drop-tx" (func $drop-tx (param i32)))
    (import "host" "drop-rx" (func $drop-rx (param i32)))

    (global $root_ctx (mut i32) (i32.const 0))

    (data (i32.const 100) "item2.wasm.feed")
    (data (i32.const 120) "0.4.0")
    (data (i32.const 140) "\00")
    (data (i32.const 160) "portable.wasm.feed")
    (data (i32.const 200) "wasm-chunk-0")
    (data (i32.const 220) "wasm-chunk-1")
    (data (i32.const 260) "{\"Ok\":[\"")
    (data (i32.const 272) "\",\"")
    (data (i32.const 280) "\"]}")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 1024) (i32.const 100))
      (i32.store (i32.const 1028) (i32.const 15))
      (i32.store (i32.const 1032) (i32.const 100))
      (i32.store (i32.const 1036) (i32.const 15))
      (i32.store (i32.const 1040) (i32.const 120))
      (i32.store (i32.const 1044) (i32.const 5))
      (i32.store (i32.const 1048) (i32.const 140))
      (i32.store (i32.const 1052) (i32.const 1))
      (i32.store (i32.const 1056) (i32.const 0))
      (i32.store (i32.const 1060) (i32.const 0))
      (i32.store (i32.const 1064) (i32.const 0))
      (i32.store (i32.const 1068) (i32.const 0))
      (i32.store (i32.const 1072) (i32.const 0))
      (i32.store (i32.const 1076) (i32.const 0))
      (i32.store (i32.const 1080) (i32.const 0))
      (i32.store (i32.const 1084) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "activate") (param $ctx i32) (param $cfg_codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (global.set $root_ctx (local.get $ctx))
      (call $provide (local.get $ctx) (i32.const 160) (i32.const 18) (i32.const 0) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 1) (i32.const 2048))
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "rehydrate") (param $ctx i32) (param i32) (param i32) (param i32) (result i32)
      (global.set $root_ctx (local.get $ctx))
      (call $provide (local.get $ctx) (i32.const 160) (i32.const 18) (i32.const 0) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 1) (i32.const 2048))
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "invoke-service") (param $cb_id i32) (param $codec i32) (param $mptr i32) (param $mlen i32) (param $pptr i32) (param $plen i32) (result i32)
      (local $tx i32)
      (local $rx i32)
      (local $pos i32)
      (local $f0_ptr i32)
      (local $f0_len i32)
      (local $f1_ptr i32)
      (local $f1_len i32)

      (call $stream-open (global.get $root_ctx) (i32.const 2) (i32.const 2048))
      (local.set $tx (i32.load (i32.const 2052)))
      (local.set $rx (i32.load (i32.const 2056)))

      (call $stream-send (local.get $tx) (i32.const 0) (i32.const 200) (i32.const 12) (i32.const 2100))
      (call $stream-send (local.get $tx) (i32.const 0) (i32.const 220) (i32.const 12) (i32.const 2100))
      (call $tx-close (local.get $tx) (i32.const 2100))
      (call $drop-tx (local.get $tx))

      (call $stream-recv (local.get $rx) (i32.const 2200))
      (local.set $f0_ptr (i32.load (i32.const 2212)))
      (local.set $f0_len (i32.load (i32.const 2216)))

      (call $stream-recv (local.get $rx) (i32.const 2240))
      (local.set $f1_ptr (i32.load (i32.const 2252)))
      (local.set $f1_len (i32.load (i32.const 2256)))

      (call $stream-recv (local.get $rx) (i32.const 2280))
      (call $rx-close (local.get $rx) (i32.const 2100))
      (call $drop-rx (local.get $rx))

      (memory.copy (i32.const 3000) (i32.const 260) (i32.const 8))
      (local.set $pos (i32.const 3008))
      (memory.copy (local.get $pos) (local.get $f0_ptr) (local.get $f0_len))
      (local.set $pos (i32.add (local.get $pos) (local.get $f0_len)))
      (memory.copy (local.get $pos) (i32.const 272) (i32.const 3))
      (local.set $pos (i32.add (i32.add (i32.const 3008) (local.get $f0_len)) (i32.const 3)))
      (memory.copy (local.get $pos) (local.get $f1_ptr) (local.get $f1_len))
      (local.set $pos (i32.add (local.get $pos) (local.get $f1_len)))
      (memory.copy (local.get $pos) (i32.const 280) (i32.const 3))
      (local.set $pos (i32.add (local.get $pos) (i32.const 3)))

      (i32.store8 (i32.const 2600) (i32.const 0))
      (i32.store8 (i32.const 2604) (i32.const 0))
      (i32.store (i32.const 2608) (local.get $mptr))
      (i32.store (i32.const 2612) (local.get $mlen))
      (i32.store (i32.const 2616) (i32.const 3000))
      (i32.store (i32.const 2620) (i32.sub (local.get $pos) (i32.const 3000)))
      (i32.const 2600)
    )

    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 2800) (i32.const 0))
      (i32.store8 (i32.const 2808) (i32.const 0))
      (i32.const 2800)
    )

    (func (export "on-portable-service-change") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "dispose") (param $reason i32) (result i32)
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "provide-service" (func $c_provide))
      (export "stream-open" (func $c_sopen))
      (export "stream-send" (func $c_ssend))
      (export "tx-close" (func $c_tx_close))
      (export "stream-recv" (func $c_srecv))
      (export "rx-close" (func $c_rx_close))
      (export "drop-tx" (func $c_drop_tx))
      (export "drop-rx" (func $c_drop_rx))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc))
  )
  (func $l_rehydrate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "rehydrate") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_service (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_event (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc))
  )
  (func $l_on_portable_service_change (param "callback-id" u32) (param "service-name" string) (param "entry" (option $t-portable-service-entry)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "on-portable-service-change") (memory $mem) (realloc $realloc))
  )
  (func $l_dispose (param "reason" $t-close-reason) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc))
  )

  (instance $guest_export
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "portable-service-entry" (type $t-portable-service-entry))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "context" (type $t-ctx))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "rehydrate" (func $l_rehydrate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "on-portable-service-change" (func $l_on_portable_service_change))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.4.0" (instance $guest_export))
)
"#;
    wat::parse_str(wat_src).expect("parse wasm stream provider WAT")
}

crate::harness::cordis_test!(
    async fn cordis_stream_cross_abi_backpressure_and_restart_cleanup() {
        let root = CoreContext::new();
        let _native_bridge = install_native_bridge(&root).expect("install native bridge");
        let bridge_svc = root
            .try_service::<NativeBridgeService>()
            .expect("NativeBridgeService installed");

        let sent_count = Arc::new(AtomicUsize::new(0));
        let provider_handle = root
            .spawn(ClosurePlugin::prepared("item2.static.provider", {
                let sent_count = Arc::clone(&sent_count);
                move |core_ctx: CoreContext| {
                    let sent_count = Arc::clone(&sent_count);
                    async move {
                        let sdk_ctx = SdkContext::from_core(core_ctx.clone());
                        let svc = BackpressureStreamFeed {
                            ctx: sdk_ctx.clone(),
                            initial_credit: NonZeroU32::new(1).unwrap(),
                            sent_count,
                            keep_open_until_restart: false,
                        };
                        let _pub = sdk_ctx
                            .provide(StreamFeedService::new(svc.clone()))
                            .expect("provide StreamFeedService");
                        let _pub_portable = sdk_ctx
                            .provide(PortableStreamFeedService::new(PortableStreamFeedImpl {
                                core_ctx,
                                inner: svc,
                            }))
                            .expect("provide PortableStreamFeedService");
                        Ok(())
                    }
                }
            }))
            .await
            .expect("spawn static stream provider");

        let consumer_sdk = SdkContext::from_core(root.clone());
        let feed = consumer_sdk
            .service::<StreamFeedService>()
            .expect("resolve StreamFeedService");

        let rx = feed.subscribe(3).await.expect("subscribe(3)");

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            sent_count.load(Ordering::SeqCst),
            1,
            "credit backpressure must block sender after initial_credit=1 until consumer grants more"
        );

        let c0 = rx.recv().await.expect("recv c0").expect("some c0");
        assert_eq!(c0.as_slice(), b"chunk-0");

        rx.grant(NonZeroU32::new(1).unwrap()).expect("grant 1");
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(sent_count.load(Ordering::SeqCst), 2);
        let c1 = rx.recv().await.expect("recv c1").expect("some c1");
        assert_eq!(c1.as_slice(), b"chunk-1");

        rx.grant(NonZeroU32::new(1).unwrap()).expect("grant 1");
        let c2 = rx.recv().await.expect("recv c2").expect("some c2");
        assert_eq!(c2.as_slice(), b"chunk-2");
        assert!(rx.recv().await.expect("eof").is_none());
        drop(rx);

        let (bridge_fiber, fctx) = capture_foreign_context(&root).await;
        let portable_svc = bind_codec_service(
            &fctx,
            &ServiceName::new("contract.portable.feed"),
            &default_portable_contract("contract.portable.feed"),
            &CodecSet::new([CodecId::Json]),
        )
        .expect("bind portable PortableStreamFeedService");
        let req_bytes = encode_portable(WireCodec::Json, &(2u32,))
            .expect("encode args")
            .as_slice()
            .to_vec();
        let resp_bytes = portable_svc
            .call("subscribe", req_bytes)
            .await
            .expect("portable subscribe(2)");
        let wire_res: WireResult<AbiStreamRxHandle> =
            decode_portable(WireCodec::Json, &AbiBytes::from_vec(resp_bytes))
                .expect("decode WireResult<AbiStreamRxHandle>");
        let wire_handle = match wire_res {
            WireResult::Ok(h) => h,
            WireResult::Err(e) => panic!("portable subscribe returned Err: {e}"),
        };
        assert_ne!(wire_handle.rx_handle, 0);

        let w0_env = match bridge_svc
            .ops()
            .stream_recv(&root, wire_handle.rx_handle)
            .await
        {
            AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).expect("some w0"),
            other => panic!("unexpected stream_recv outcome: {other:?}"),
        };
        let w0: Vec<u8> = decode_portable(w0_env.codec, &w0_env.payload).expect("decode w0");
        assert_eq!(w0.as_slice(), b"chunk-0");

        bridge_svc
            .ops()
            .stream_grant(&root, wire_handle.rx_handle, 1)
            .expect("wire grant");
        let w1_env = match bridge_svc
            .ops()
            .stream_recv(&root, wire_handle.rx_handle)
            .await
        {
            AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).expect("some w1"),
            other => panic!("unexpected stream_recv outcome: {other:?}"),
        };
        let w1: Vec<u8> = decode_portable(w1_env.codec, &w1_env.payload).expect("decode w1");
        assert_eq!(w1.as_slice(), b"chunk-1");

        let eof = match bridge_svc
            .ops()
            .stream_recv(&root, wire_handle.rx_handle)
            .await
        {
            AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt),
            other => panic!("unexpected stream_recv eof outcome: {other:?}"),
        };
        assert!(eof.is_none(), "expected wire stream EOF");
        let _ = bridge_svc.ops().stream_close(&root, wire_handle.rx_handle);

        provider_handle
            .dispose()
            .await
            .expect("dispose part A/B provider");

        let executor = WasmtimeExecutor::new().expect("create wasm executor");
        let wasm_bytes = build_wasm_stream_provider_component();
        let wasm_def =
            WasmComponentDefinition::from_bytes("item2.wasm.feed", "item2.wasm.feed", wasm_bytes)
                .expect("valid wasm stream def")
                .with_authority(standard_test_authority("item2.wasm.feed", &[]));
        let wasm_handle = root
            .spawn(
                executor
                    .prepare_plugin(wasm_def)
                    .expect("prepare wasm feed"),
            )
            .await
            .expect("spawn wasm feed");

        let wasm_feed = consumer_sdk
            .service::<WasmStreamFeedService>()
            .expect("resolve WasmStreamFeedService via StaticBridgePortableTransport");
        let chunks = wasm_feed.subscribe(2).await.expect("wasm subscribe");
        assert_eq!(
            chunks,
            vec!["wasm-chunk-0".to_owned(), "wasm-chunk-1".to_owned()]
        );
        wasm_handle.dispose().await.expect("dispose wasm feed");

        let restart_sent = Arc::new(AtomicUsize::new(0));
        let restart_provider = root
            .spawn(ClosurePlugin::prepared("item2.restart.provider", {
                let restart_sent = Arc::clone(&restart_sent);
                move |core_ctx: CoreContext| {
                    let restart_sent = Arc::clone(&restart_sent);
                    async move {
                        let sdk_ctx = SdkContext::from_core(core_ctx.clone());
                        let svc = BackpressureStreamFeed {
                            ctx: sdk_ctx.clone(),
                            initial_credit: NonZeroU32::new(2).unwrap(),
                            sent_count: restart_sent,
                            keep_open_until_restart: true,
                        };
                        let _pub = sdk_ctx
                            .provide(PortableStreamFeedService::new(PortableStreamFeedImpl {
                                core_ctx,
                                inner: svc,
                            }))
                            .expect("provide restart PortableStreamFeedService");
                        Ok(())
                    }
                }
            }))
            .await
            .expect("spawn restart provider");

        let restart_feed = consumer_sdk
            .service::<PortableStreamFeedService>()
            .expect("resolve restart PortableStreamFeedService");
        let restart_handle = restart_feed.subscribe(1).await.expect("subscribe(1)");
        let first_env = match bridge_svc
            .ops()
            .stream_recv(&root, restart_handle.rx_handle)
            .await
        {
            AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).expect("some first"),
            other => panic!("unexpected first stream_recv outcome: {other:?}"),
        };
        let first: Vec<u8> =
            decode_portable(first_env.codec, &first_env.payload).expect("decode first");
        assert_eq!(first.as_slice(), b"chunk-0");

        let snap_open = fctx
            .portable_capability_snapshot()
            .expect("portable capability snapshot while stream is open");
        assert!(
            snap_open.streams >= 1,
            "PortableCapabilitySnapshot.streams must be >= 1 while stream is open, got {}",
            snap_open.streams
        );

        let root_for_wait = root.clone();
        let bridge_for_wait = Arc::clone(&bridge_svc);
        let rx_id = restart_handle.rx_handle;
        let next_fut = tokio::spawn(async move {
            bridge_for_wait
                .ops()
                .stream_recv(&root_for_wait, rx_id)
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        restart_provider
            .restart()
            .await
            .expect("restart provider fiber");

        let term = tokio::time::timeout(Duration::from_secs(2), next_fut)
            .await
            .expect("stream must terminate deterministically on provider restart")
            .expect("join next_fut");
        let terminated = match term {
            AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).is_none(),
            AbiOutcome::Err(_) | AbiOutcome::Panicked(_) => true,
        };
        assert!(
            terminated,
            "expected deterministic stream termination after restart"
        );

        let snap = fctx
            .portable_capability_snapshot()
            .expect("portable capability snapshot");
        assert_eq!(
            snap.streams, 0,
            "PortableCapabilitySnapshot.streams must be 0 after provider restart"
        );

        restart_provider
            .dispose()
            .await
            .expect("dispose restart provider");
        bridge_fiber.dispose().await.expect("dispose bridge fiber");
    }
);
