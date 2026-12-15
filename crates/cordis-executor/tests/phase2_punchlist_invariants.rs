//! Phase 2 Punchlist Forward / Invariant Tests:
//! - Item 1: Real WAT Wasm Component exercising `new-service-realm`,
//!   `with-service-realms`, `with-child-scope`, and `derived_context_count() == 0`.
//! - Item 2: `#[cordis_service]` async `CordisStreamRx<AlignedBytes16>` across
//!   Static -> Static, Static -> Portable/Wire, and Wasm -> Static, credit
//!   backpressure blocking, and deterministic termination + `streams == 0` on
//!   provider Fiber `restart()`.
//! - Item 3: Two-runtime in-memory pipe bridge (`BridgeExportPlugin` +
//!   `BridgeImportPlugin`) using ONLY `cordis-plugin-sdk` public APIs with
//!   dynamic portable service forwarding, prefix wire events, and `origin_tag`
//!   echo-loop prevention.
//! - Item 5: `WasmAllocationMode::Pooling` executing 100 consecutive
//!   `activate -> hibernate -> rehydrate` cycles with zero slot leaks.

#![cfg(feature = "experimental-foreign")]
#![allow(missing_docs)]

use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context as CoreContext, Plugin, PreparedPlugin};
use cordis_executor::{
    CodecId, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
    WasmAllocationMode, WasmCapabilityGrant, WasmComponentDefinition, WasmResourceLimits,
    WasmtimeExecutor, bind_codec_service, install_native_bridge,
};
use cordis_plugin_abi::c_abi_v1::{CODEC_CBOR, CODEC_JSON, CODEC_MASK_ALL_RUST, CODEC_POSTCARD, CODEC_RKYV};
use cordis_plugin_sdk::event::ListenerOptions;
use cordis_plugin_sdk::{
    AlignedBytes16, Context as SdkContext, CordisPortableCodec, CordisStreamRx,
    CordisStreamWireHandle, PluginError, PluginResult, WireCodec, cordis_service,
};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

fn abi_tag_to_wire_codec(tag: u8) -> WireCodec {
    match tag {
        CODEC_RKYV => WireCodec::Rkyv,
        CODEC_CBOR => WireCodec::Cbor,
        CODEC_POSTCARD => WireCodec::Postcard,
        CODEC_JSON => WireCodec::Json,
        _ => WireCodec::Json,
    }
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
            let _ = context.bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            );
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

async fn capture_foreign_context(
    root: &CoreContext,
) -> (cordis_core::FiberHandle, ForeignContext) {
    let slot = Arc::new(Mutex::new(None));
    let plugin = ForeignPlugin::new("phase2-host-bridge", Arc::new(HostBridgeExecutor));
    let input = plugin.prepare(CaptureContextDef(Arc::clone(&slot))).unwrap();
    let prepared = PreparedPlugin::from_input(plugin, input);
    let fiber = root.spawn(prepared).await.expect("spawn host bridge");
    let fctx = slot.lock().clone().expect("captured ForeignContext");
    (fiber, fctx)
}

type BoxApplyFuture = Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send>>;

struct ClosurePlugin {
    name: &'static str,
    apply_fn: Arc<dyn Fn(CoreContext) -> BoxApplyFuture + Send + Sync>,
}

impl ClosurePlugin {
    fn prepared<F, Fut>(name: &'static str, f: F) -> PreparedPlugin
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

// ===========================================================================
// Item 1: Wasm context-handle routing (realms + child scopes + zero leaks)
// ===========================================================================

fn build_item1_context_routing_component() -> Vec<u8> {
    let wat_src = r#"
(component
  (import "cordis:plugin/types@0.2.0" (instance $types
    (type $d-codec (enum "rkyv" "cbor" "json" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-event-role (enum "observer" "responder" "mapper" "around"))
    (export "event-role" (type $i-event-role (eq $d-event-role)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-capability-grant (record (field "name" string) (field "scope" string)))
    (export "capability-grant" (type $i-capability-grant (eq $d-capability-grant)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-plugin-error (record (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-realm-mapping (record (field "service-name" string) (field "realm-handle" u64)))
    (export "realm-mapping" (type $i-realm-mapping (eq $d-realm-mapping)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "required-capabilities" (list $i-capability-grant))
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "event-role" (type $t-event-role))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "realm-mapping" (type $t-realm-mapping))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.2.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "event-role" (type $h-event-role (eq $t-event-role)))
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))
    (export "realm-mapping" (type $h-realm-mapping (eq $t-realm-mapping)))

    (export "provide-service" (func
      (param "ctx-handle" u64)
      (param "service-name" string)
      (param "contract-id" string)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result u64 (error $h-plugin-error)))
    ))
    (export "unpublish-service" (func
      (param "pub-handle" u64)
      (result (result (error $h-plugin-error)))
    ))
    (export "call-service" (func
      (param "ctx-handle" u64)
      (param "service-name" string)
      (param "contract-id" string)
      (param "codec" $h-codec)
      (param "method" string)
      (param "payload" (list u8))
      (result (result $h-service-envelope (error $h-plugin-error)))
    ))
    (export "subscribe-event" (func
      (param "ctx-handle" u64)
      (param "event-name" string)
      (param "role" $h-event-role)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (param "listener-flags" u8)
      (result (result u32 (error $h-plugin-error)))
    ))
    (export "emit-event" (func
      (param "ctx-handle" u64)
      (param "event-name" string)
      (param "scoped" bool)
      (param "codec" $h-codec)
      (param "payload" (list u8))
      (param "origin-tag" (option u64))
      (result (result (error $h-plugin-error)))
    ))
    (export "new-service-realm" (func (result (result u64 (error $h-plugin-error)))))
    (export "with-service-realms" (func
      (param "ctx-handle" u64)
      (param "mappings" (list $h-realm-mapping))
      (result (result u64 (error $h-plugin-error)))
    ))
    (export "with-child-scope" (func (param "ctx-handle" u64) (result (result u64 (error $h-plugin-error)))))
    (export "drop-handle" (func (param "handle-kind" u8) (param "handle-id" u64)))
  ))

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

  (alias export $host "provide-service" (func $f_provide))
  (alias export $host "unpublish-service" (func $f_unpublish))
  (alias export $host "call-service" (func $f_call))
  (alias export $host "subscribe-event" (func $f_subscribe))
  (alias export $host "emit-event" (func $f_emit))
  (alias export $host "new-service-realm" (func $f_new_realm))
  (alias export $host "with-service-realms" (func $f_with_realms))
  (alias export $host "with-child-scope" (func $f_with_child))
  (alias export $host "drop-handle" (func $f_drop))

  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_unpublish (canon lower (func $f_unpublish) (memory $mem) (realloc $realloc)))
  (core func $c_call (canon lower (func $f_call) (memory $mem) (realloc $realloc)))
  (core func $c_subscribe (canon lower (func $f_subscribe) (memory $mem) (realloc $realloc)))
  (core func $c_emit (canon lower (func $f_emit) (memory $mem) (realloc $realloc)))
  (core func $c_new_realm (canon lower (func $f_new_realm) (memory $mem) (realloc $realloc)))
  (core func $c_with_realms (canon lower (func $f_with_realms) (memory $mem) (realloc $realloc)))
  (core func $c_with_child (canon lower (func $f_with_child) (memory $mem) (realloc $realloc)))
  (core func $c_drop (canon lower (func $f_drop) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    ;; provide-service(ctx:i64, name_p:i32, name_l:i32, cid_p:i32, cid_l:i32, codecs_p:i32, codecs_l:i32, cb_id:i32, retptr:i32)
    (import "host" "provide-service" (func $provide (param i64 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "unpublish-service" (func $unpublish (param i64 i32)))
    ;; call-service(ctx:i64, name_p:i32, name_l:i32, cid_p:i32, cid_l:i32, codec:i32, m_p:i32, m_l:i32, p_p:i32, p_l:i32, retptr:i32)
    (import "host" "call-service" (func $call (param i64 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32)))
    ;; subscribe-event(ctx:i64, ev_p:i32, ev_l:i32, role:i32, codecs_p:i32, codecs_l:i32, cb_id:i32, flags:i32, retptr:i32)
    (import "host" "subscribe-event" (func $subscribe (param i64 i32 i32 i32 i32 i32 i32 i32 i32)))
    ;; emit-event(ctx:i64, ev_p:i32, ev_l:i32, scoped:i32, codec:i32, p_p:i32, p_l:i32, opt_tag:i32, opt_val:i64, retptr:i32)
    (import "host" "emit-event" (func $emit (param i64 i32 i32 i32 i32 i32 i32 i32 i64 i32)))
    (import "host" "new-service-realm" (func $new-realm (param i32)))
    (import "host" "with-service-realms" (func $with-realms (param i64 i32 i32 i32)))
    (import "host" "with-child-scope" (func $with-child (param i64 i32)))
    (import "host" "drop-handle" (func $drop-handle (param i32 i64)))

    (global $ctx_a (mut i64) (i64.const 0))
    (global $ctx_b (mut i64) (i64.const 0))
    (global $child_1 (mut i64) (i64.const 0))
    (global $child_2 (mut i64) (i64.const 0))
    (global $a_ok (mut i32) (i32.const 0))
    (global $b_ok (mut i32) (i32.const 0))
    (global $child1_hits (mut i32) (i32.const 0))
    (global $child2_hits (mut i32) (i32.const 0))
    (global $ephemeral_pub (mut i64) (i64.const 0))

    (data (i32.const 100) "item1.ctx")         ;; len 9
    (data (i32.const 120) "0.1.0")             ;; len 5
    (data (i32.const 140) "\02")               ;; codec = json (2)
    (data (i32.const 160) "realm.echo")        ;; len 10
    (data (i32.const 180) "probe.verify")      ;; len 12
    (data (i32.const 200) "scope/ping")        ;; len 10
    (data (i32.const 220) "ping")              ;; len 4
    (data (i32.const 240) "from-realm-a")      ;; len 12
    (data (i32.const 260) "from-realm-b")      ;; len 12
    (data (i32.const 280) "{}")                ;; len 2
    (data (i32.const 300) "state.v1")          ;; len 8
    (data (i32.const 320) "item1.ephemeral")   ;; len 15

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 1024) (i32.const 100))
      (i32.store (i32.const 1028) (i32.const 9))
      (i32.store (i32.const 1032) (i32.const 100))
      (i32.store (i32.const 1036) (i32.const 9))
      (i32.store (i32.const 1040) (i32.const 120))
      (i32.store (i32.const 1044) (i32.const 5))
      (i32.store (i32.const 1048) (i32.const 140))
      (i32.store (i32.const 1052) (i32.const 1))
      (i32.store (i32.const 1056) (i32.const 0))
      (i32.store (i32.const 1060) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "activate") (param $cfg_codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (local $realm_a i64)
      (local $realm_b i64)
      (local $pay_ptr i32)

      ;; 1. Allocate two isolated service realms
      (call $new-realm (i32.const 2048))
      (local.set $realm_a (i64.load (i32.const 2056)))
      (call $new-realm (i32.const 2048))
      (local.set $realm_b (i64.load (i32.const 2056)))

      ;; 2. Derive ctx_a = with-service-realms(0, [("realm.echo", realm_a)])
      (i32.store (i32.const 2104) (i32.const 160))
      (i32.store (i32.const 2108) (i32.const 10))
      (i64.store (i32.const 2112) (local.get $realm_a))
      (call $with-realms (i64.const 0) (i32.const 2104) (i32.const 1) (i32.const 2048))
      (global.set $ctx_a (i64.load (i32.const 2056)))

      ;; 3. Derive ctx_b = with-service-realms(0, [("realm.echo", realm_b)])
      (i32.store (i32.const 2104) (i32.const 160))
      (i32.store (i32.const 2108) (i32.const 10))
      (i64.store (i32.const 2112) (local.get $realm_b))
      (call $with-realms (i64.const 0) (i32.const 2104) (i32.const 1) (i32.const 2048))
      (global.set $ctx_b (i64.load (i32.const 2056)))

      ;; 4. Call host-provided "realm.echo" on root ctx (handle=0) -> MUST succeed (tag == 0)
      (call $call (i64.const 0) (i32.const 160) (i32.const 10) (i32.const 160) (i32.const 10) (i32.const 2) (i32.const 220) (i32.const 4) (i32.const 280) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 0))
        (then (global.set $a_ok (i32.const 1)))
      )

      ;; 5. Call "realm.echo" on isolated ctx_a (empty realm_a) -> MUST fail (tag == 1), proving ctx-handle routing!
      (call $call (global.get $ctx_a) (i32.const 160) (i32.const 10) (i32.const 160) (i32.const 10) (i32.const 2) (i32.const 220) (i32.const 4) (i32.const 280) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 1))
        (then (global.set $b_ok (i32.const 1)))
      )

      ;; 6. Derive two sibling child scopes and subscribe on both
      (call $with-child (i64.const 0) (i32.const 2048))
      (global.set $child_1 (i64.load (i32.const 2056)))
      (call $with-child (i64.const 0) (i32.const 2048))
      (global.set $child_2 (i64.load (i32.const 2056)))

      ;; Emit a tagged event from child_1 BEFORE self-subscribing (observed by host, proving origin-tag WIT wire path)
      (call $emit (global.get $child_1) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 2) (i32.const 280) (i32.const 2) (i32.const 1) (i64.const 777) (i32.const 2048))

      (call $subscribe (global.get $child_1) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 140) (i32.const 1) (i32.const 10) (i32.const 0) (i32.const 2048))
      (call $subscribe (global.get $child_2) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 140) (i32.const 1) (i32.const 20) (i32.const 0) (i32.const 2048))

      ;; 8. Provide root probe service "probe.verify" (cb=3) and ephemeral service "item1.ephemeral" (cb=4)
      (call $provide (i64.const 0) (i32.const 180) (i32.const 12) (i32.const 300) (i32.const 8) (i32.const 140) (i32.const 1) (i32.const 3) (i32.const 2048))
      (call $provide (i64.const 0) (i32.const 320) (i32.const 15) (i32.const 300) (i32.const 8) (i32.const 140) (i32.const 1) (i32.const 4) (i32.const 2048))
      (global.set $ephemeral_pub (i64.load (i32.const 2056)))

      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "invoke-service") (param $cb_id i32) (param $codec i32) (param $mptr i32) (param $mlen i32) (param $pptr i32) (param $plen i32) (result i32)
      (if (i32.eq (local.get $cb_id) (i32.const 1))
        (then
          (i32.store8 (i32.const 2600) (i32.const 0))
          (i32.store8 (i32.const 2604) (i32.const 2))
          (i32.store (i32.const 2608) (local.get $mptr))
          (i32.store (i32.const 2612) (local.get $mlen))
          (i32.store (i32.const 2616) (i32.const 240))
          (i32.store (i32.const 2620) (i32.const 12))
          (return (i32.const 2600))
        )
      )
      (if (i32.eq (local.get $cb_id) (i32.const 2))
        (then
          (i32.store8 (i32.const 2600) (i32.const 0))
          (i32.store8 (i32.const 2604) (i32.const 2))
          (i32.store (i32.const 2608) (local.get $mptr))
          (i32.store (i32.const 2612) (local.get $mlen))
          (i32.store (i32.const 2616) (i32.const 260))
          (i32.store (i32.const 2620) (i32.const 12))
          (return (i32.const 2600))
        )
      )
      (if (i32.eq (local.get $cb_id) (i32.const 4))
        (then
          (i32.store8 (i32.const 2600) (i32.const 0))
          (i32.store8 (i32.const 2604) (i32.const 2))
          (i32.store (i32.const 2608) (local.get $mptr))
          (i32.store (i32.const 2612) (local.get $mlen))
          (i32.store (i32.const 2616) (i32.const 240))
          (i32.store (i32.const 2620) (i32.const 12))
          (return (i32.const 2600))
        )
      )
      ;; cb_id == 3 ("probe.verify"):
      ;;   method[0] == 'd' (100, "drop_derived") -> drop all 4 derived contexts (kind=3)
      ;;   method[0] == 'u' (117, "unpublish")    -> unpublish-service(ephemeral_pub)
      (if (i32.eq (i32.load8_u (local.get $mptr)) (i32.const 100))
        (then
          (call $drop-handle (i32.const 3) (global.get $ctx_a))
          (call $drop-handle (i32.const 3) (global.get $ctx_b))
          (call $drop-handle (i32.const 3) (global.get $child_1))
          (call $drop-handle (i32.const 3) (global.get $child_2))
        )
      )
      (if (i32.eq (i32.load8_u (local.get $mptr)) (i32.const 117))
        (then
          (call $unpublish (global.get $ephemeral_pub) (i32.const 2048))
        )
      )
      (i32.store8 (i32.const 2700) (global.get $a_ok))
      (i32.store8 (i32.const 2701) (global.get $b_ok))
      (i32.store8 (i32.const 2702) (global.get $child1_hits))
      (i32.store8 (i32.const 2703) (global.get $child2_hits))
      (i32.store8 (i32.const 2600) (i32.const 0))
      (i32.store8 (i32.const 2604) (i32.const 2))
      (i32.store (i32.const 2608) (local.get $mptr))
      (i32.store (i32.const 2612) (local.get $mlen))
      (i32.store (i32.const 2616) (i32.const 2700))
      (i32.store (i32.const 2620) (i32.const 4))
      (i32.const 2600)
    )

    (func (export "invoke-event") (param $cb_id i32) (param $codec i32) (param $nptr i32) (param $nlen i32) (param $pptr i32) (param $plen i32) (result i32)
      (if (i32.eq (local.get $cb_id) (i32.const 10))
        (then (global.set $child1_hits (i32.add (global.get $child1_hits) (i32.const 1))))
      )
      (if (i32.eq (local.get $cb_id) (i32.const 20))
        (then (global.set $child2_hits (i32.add (global.get $child2_hits) (i32.const 1))))
      )
      (i32.store8 (i32.const 2800) (i32.const 0))
      (i32.store8 (i32.const 2804) (i32.const 0))
      (i32.const 2800)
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
      (export "unpublish-service" (func $c_unpublish))
      (export "call-service" (func $c_call))
      (export "subscribe-event" (func $c_subscribe))
      (export "emit-event" (func $c_emit))
      (export "new-service-realm" (func $c_new_realm))
      (export "with-service-realms" (func $c_with_realms))
      (export "with-child-scope" (func $c_with_child))
      (export "drop-handle" (func $c_drop))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_service (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_event (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc))
  )
  (func $l_dispose (param "reason" $t-close-reason) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc))
  )

  (instance $guest_export
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.2.0" (instance $guest_export))
)
"#;
    wat::parse_str(wat_src).expect("parse item1 WAT component")
}

#[tokio::test]
async fn item1_wasm_context_handle_realms_child_scope_and_zero_leaks() {
    let executor = WasmtimeExecutor::new().expect("create executor");
    let root = CoreContext::new();
    let _native_bridge = install_native_bridge(&root).expect("install native bridge");

    // Host provides "realm.echo" in the root realm AND listens for the guest's tagged event.
    let seen_origin = Arc::new(Mutex::new(None::<Option<u64>>));
    let _host_provider = root
        .spawn(ClosurePlugin::prepared("item1.host.provider", {
            let seen_origin = Arc::clone(&seen_origin);
            move |core_ctx: CoreContext| {
                let seen_origin = Arc::clone(&seen_origin);
                async move {
                    let sdk = SdkContext::from_core(core_ctx);
                    let _pub = sdk
                        .provide_dynamic_portable_service(
                            "realm.echo",
                            CODEC_MASK_ALL_RUST,
                            |_codec, _method, _payload| async move {
                                Ok(AlignedBytes16::from_slice(b"from-root"))
                            },
                        )
                        .expect("provide root realm.echo");
                    sdk.on_wire_prefix_with(
                        "scope/",
                        ListenerOptions::default(),
                        CODEC_MASK_ALL_RUST,
                        move |_name, _codec, _payload, origin| {
                            let seen_origin = Arc::clone(&seen_origin);
                            async move {
                                *seen_origin.lock() = Some(origin);
                                Ok(())
                            }
                        },
                    )
                    .expect("observe scope/");
                    Ok(())
                }
            }
        }))
        .await
        .expect("spawn host provider");

    let bytes = build_item1_context_routing_component();
    let def = WasmComponentDefinition::from_bytes("item1.ctx", "item1.ctx", bytes)
        .expect("valid item1 component")
        .with_capabilities(WasmCapabilityGrant::all_standard());

    let handle = root
        .spawn(executor.prepare_plugin(def).expect("prepare item1"))
        .await
        .expect("spawn item1");

    // 4 derived contexts were created: ctx_a, ctx_b, child_1, child_2.
    assert_eq!(
        executor.derived_context_count(),
        4,
        "expected 4 live derived contexts (2 service realms + 2 child scopes)"
    );
    assert_eq!(
        *seen_origin.lock(),
        Some(Some(777)),
        "WIT emit-event must propagate origin_tag=Some(777) end-to-end"
    );

    // Emit "scope/ping" from root so both derived child scopes receive it without self-reentry.
    let root_sdk = SdkContext::from_core(root.clone());
    root_sdk
        .emit_wire_tagged(
            "scope/ping",
            false,
            WireCodec::Json,
            AlignedBytes16::from_slice(b"{}"),
            None,
        )
        .await
        .expect("emit scope/ping from root");

    let (_bridge, fctx) = capture_foreign_context(&root).await;
    let contract = PortableContract::new("cordis.portable", "codec-v1", "state.v1", "1.0.0", [0u8; 32])
        .expect("contract");
    let probe = bind_codec_service(
        &fctx,
        &ServiceName::new("probe.verify"),
        &contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind probe.verify");

    let summary = probe.call("check", b"{}".to_vec()).await.expect("check");
    assert_eq!(
        summary,
        vec![1, 1, 1, 1],
        "expected root_ok=1, isolated_ctx_a_denied=1, child1_hits=1, child2_hits=1"
    );

    // Verify `item1.ephemeral` is live before unpublish, then withdraw via WIT `unpublish-service`.
    let ephemeral = bind_codec_service(
        &fctx,
        &ServiceName::new("item1.ephemeral"),
        &contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind item1.ephemeral before unpublish");
    assert_eq!(
        ephemeral.call("ping", b"{}".to_vec()).await.expect("call ephemeral"),
        b"from-realm-a".to_vec()
    );
    let _ = probe
        .call("unpublish", b"{}".to_vec())
        .await
        .expect("unpublish ephemeral");
    assert!(
        bind_codec_service(
            &fctx,
            &ServiceName::new("item1.ephemeral"),
            &contract,
            &CodecSet::new([CodecId::Json]),
        )
        .await
        .is_err(),
        "unpublish-service must actually withdraw item1.ephemeral from the service registry"
    );

    // Drop all 4 derived context handles via WIT `drop-handle` and assert zero leaks.
    let _ = probe
        .call("drop_derived", b"{}".to_vec())
        .await
        .expect("drop_derived");
    assert_eq!(
        executor.derived_context_count(),
        0,
        "derived_context_count must drop to 0 after explicit drop-handle"
    );

    handle.dispose().await.expect("dispose item1");
    assert_eq!(executor.derived_context_count(), 0);
    assert_eq!(executor.live_store_count(), 0);
}

// ===========================================================================
// Item 2: CordisStreamTx/Rx cross-ABI, backpressure, and Fiber::restart()
// ===========================================================================

#[cordis_service(name = "phase2.stream.feed", portable = true)]
pub trait StreamFeed: Send + Sync + 'static {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<AlignedBytes16>>;
}

#[derive(Clone)]
struct BackpressureStreamFeed {
    ctx: SdkContext,
    initial_credit: usize,
    sent_count: Arc<AtomicUsize>,
    keep_open_until_restart: bool,
}

impl StreamFeed for BackpressureStreamFeed {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<AlignedBytes16>> {
        let (tx, rx) = self
            .ctx
            .open_stream::<AlignedBytes16>(self.initial_credit)?;
        let sent_count = Arc::clone(&self.sent_count);
        let keep_open = self.keep_open_until_restart;
        let _ = self.ctx.spawn_task(async move {
            for idx in 0..count {
                let payload = AlignedBytes16::from_slice(format!("chunk-{idx}").as_bytes());
                if tx.send(payload).await.is_err() {
                    return;
                }
                sent_count.fetch_add(1, Ordering::SeqCst);
            }
            if keep_open {
                // Hold tx alive until Fiber restart cancels/anchors close.
                let _keep = tx;
                std::future::pending::<()>().await;
            } else {
                tx.finish();
            }
        });
        Ok(rx)
    }
}

#[cordis_service(name = "phase2.wasm.feed", portable = true)]
pub trait WasmStreamFeed: Send + Sync + 'static {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<AlignedBytes16>>;
}

fn build_item2_wasm_stream_provider_component() -> Vec<u8> {
    let wat_src = r#"
(component
  (import "cordis:plugin/types@0.2.0" (instance $types
    (type $d-codec (enum "rkyv" "cbor" "json" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-capability-grant (record (field "name" string) (field "scope" string)))
    (export "capability-grant" (type $i-capability-grant (eq $d-capability-grant)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-plugin-error (record (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-stream-pair (record (field "tx-handle" u64) (field "rx-handle" u64)))
    (export "stream-pair" (type $i-stream-pair (eq $d-stream-pair)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "required-capabilities" (list $i-capability-grant))
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "stream-pair" (type $t-stream-pair))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.2.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))
    (export "stream-pair" (type $h-stream-pair (eq $t-stream-pair)))

    (export "provide-service" (func
      (param "ctx-handle" u64)
      (param "service-name" string)
      (param "contract-id" string)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result u64 (error $h-plugin-error)))
    ))
    (export "stream-open" (func (param "initial-credit" u32) (result (result $h-stream-pair (error $h-plugin-error)))))
    (export "stream-send" (func (param "tx-handle" u64) (param "codec" $h-codec) (param "payload" (list u8)) (result (result (error $h-plugin-error)))))
    (export "stream-close" (func (param "handle" u64) (result (result (error $h-plugin-error)))))
  ))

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

  (alias export $host "provide-service" (func $f_provide))
  (alias export $host "stream-open" (func $f_sopen))
  (alias export $host "stream-send" (func $f_ssend))
  (alias export $host "stream-close" (func $f_sclose))

  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_sopen (canon lower (func $f_sopen) (memory $mem) (realloc $realloc)))
  (core func $c_ssend (canon lower (func $f_ssend) (memory $mem) (realloc $realloc)))
  (core func $c_sclose (canon lower (func $f_sclose) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide-service" (func $provide (param i64 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "stream-open" (func $stream-open (param i32 i32)))
    (import "host" "stream-send" (func $stream-send (param i64 i32 i32 i32 i32)))
    (import "host" "stream-close" (func $stream-close (param i64 i32)))

    (data (i32.const 100) "item2.wasm.feed") ;; len 15
    (data (i32.const 120) "0.1.0")           ;; len 5
    (data (i32.const 140) "\02")             ;; codec = json (2)
    (data (i32.const 160) "phase2.wasm.feed");; len 16
    (data (i32.const 200) "wasm-chunk-0")    ;; len 12
    (data (i32.const 220) "wasm-chunk-1")    ;; len 12
    (data (i32.const 260) "{\"Ok\":{\"rx_handle\":") ;; len 19
    (data (i32.const 290) ",\"codec\":3}}")        ;; len 12

    (func $write_u64 (param $val i64) (param $dst i32) (result i32)
      (local $tmp i32)
      (local $len i32)
      (local $i i32)
      (local.set $tmp (i32.const 3500))
      (if (i64.eq (local.get $val) (i64.const 0))
        (then
          (i32.store8 (local.get $dst) (i32.const 48))
          (return (i32.const 1))
        )
      )
      (loop $digits
        (i32.store8
          (i32.add (local.get $tmp) (local.get $len))
          (i32.add (i32.const 48) (i32.wrap_i64 (i64.rem_u (local.get $val) (i64.const 10))))
        )
        (local.set $len (i32.add (local.get $len) (i32.const 1)))
        (local.set $val (i64.div_u (local.get $val) (i64.const 10)))
        (br_if $digits (i64.gt_u (local.get $val) (i64.const 0)))
      )
      (local.set $i (i32.const 0))
      (loop $rev
        (i32.store8
          (i32.add (local.get $dst) (local.get $i))
          (i32.load8_u (i32.add (local.get $tmp) (i32.sub (i32.sub (local.get $len) (i32.const 1)) (local.get $i))))
        )
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $rev (i32.lt_u (local.get $i) (local.get $len)))
      )
      (local.get $len)
    )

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
      (i32.const 1024)
    )

    (func (export "activate") (param $cfg_codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      ;; Note: contract-id matches service-name "phase2.wasm.feed" so Static SDK proxy matches!
      (call $provide (i64.const 0) (i32.const 160) (i32.const 16) (i32.const 160) (i32.const 16) (i32.const 140) (i32.const 1) (i32.const 1) (i32.const 2048))
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "invoke-service") (param $cb_id i32) (param $codec i32) (param $mptr i32) (param $mlen i32) (param $pptr i32) (param $plen i32) (result i32)
      (local $tx i64)
      (local $rx i64)
      (local $pos i32)
      (local $dlen i32)

      ;; stream-open(initial_credit = 2) -> result<stream-pair, plugin-error> at 2048 (tag +0, tx +8, rx +16)
      (call $stream-open (i32.const 2) (i32.const 2048))
      (local.set $tx (i64.load (i32.const 2056)))
      (local.set $rx (i64.load (i32.const 2064)))

      ;; Push two frames (codec = json = 2) and close tx
      (call $stream-send (local.get $tx) (i32.const 2) (i32.const 200) (i32.const 12) (i32.const 2100))
      (call $stream-send (local.get $tx) (i32.const 2) (i32.const 220) (i32.const 12) (i32.const 2100))
      (call $stream-close (local.get $tx) (i32.const 2100))

      ;; Build JSON payload at 3000: {"Ok":{"rx_handle":<rx>,"codec":3}}
      (memory.copy (i32.const 3000) (i32.const 260) (i32.const 19))
      (local.set $pos (i32.const 3019))
      (local.set $dlen (call $write_u64 (local.get $rx) (local.get $pos)))
      (local.set $pos (i32.add (local.get $pos) (local.get $dlen)))
      (memory.copy (local.get $pos) (i32.const 290) (i32.const 12))
      (local.set $pos (i32.add (local.get $pos) (i32.const 12)))

      (i32.store8 (i32.const 2600) (i32.const 0))
      (i32.store8 (i32.const 2604) (i32.const 2))
      (i32.store (i32.const 2608) (local.get $mptr))
      (i32.store (i32.const 2612) (local.get $mlen))
      (i32.store (i32.const 2616) (i32.const 3000))
      (i32.store (i32.const 2620) (i32.sub (local.get $pos) (i32.const 3000)))
      (i32.const 2600)
    )

    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 2800) (i32.const 0))
      (i32.store8 (i32.const 2804) (i32.const 0))
      (i32.const 2800)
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
      (export "stream-close" (func $c_sclose))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_service (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_event (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc))
  )
  (func $l_dispose (param "reason" $t-close-reason) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc))
  )

  (instance $guest_export
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.2.0" (instance $guest_export))
)
"#;
    wat::parse_str(wat_src).expect("parse item2 wasm stream provider WAT")
}

#[tokio::test]
async fn item2_cordis_stream_cross_abi_backpressure_and_restart_cleanup() {
    let root = CoreContext::new();
    let _native_bridge = install_native_bridge(&root).expect("install native bridge");

    // Part A: Static -> Static (Native lane) with credit backpressure (initial_credit = 1)
    let sent_count = Arc::new(AtomicUsize::new(0));
    let provider_handle = root
        .spawn(ClosurePlugin::prepared("item2.static.provider", {
            let sent_count = Arc::clone(&sent_count);
            move |core_ctx: CoreContext| {
                let sent_count = Arc::clone(&sent_count);
                async move {
                    let sdk_ctx = SdkContext::from_core(core_ctx);
                    let svc = BackpressureStreamFeed {
                        ctx: sdk_ctx.clone(),
                        initial_credit: 1,
                        sent_count,
                        keep_open_until_restart: false,
                    };
                    let _pub = sdk_ctx
                        .provide(StreamFeedService::new(svc))
                        .expect("provide StreamFeedService");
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

    let mut rx = feed.subscribe(3).await.expect("subscribe(3)");

    // With initial_credit = 1, sender sends chunk-0 immediately and MUST block before chunk-1.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        sent_count.load(Ordering::SeqCst),
        1,
        "credit backpressure must block sender after initial_credit=1 until consumer grants more"
    );

    let c0 = rx.recv().await.expect("recv c0").expect("some c0");
    assert_eq!(c0.as_slice(), b"chunk-0");

    // Grant 1 more credit -> sender sends chunk-1 and blocks again before chunk-2.
    rx.grant(1).expect("grant 1");
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(sent_count.load(Ordering::SeqCst), 2);
    let c1 = rx.recv().await.expect("recv c1").expect("some c1");
    assert_eq!(c1.as_slice(), b"chunk-1");

    // Grant 1 more credit -> chunk-2 arrives, then EOF.
    rx.grant(1).expect("grant 1");
    let c2 = rx.recv().await.expect("recv c2").expect("some c2");
    assert_eq!(c2.as_slice(), b"chunk-2");
    assert!(rx.recv().await.expect("eof").is_none());

    // Part B: Static -> Portable/Wire (Stabby/Wasm codec lane)
    let (_bridge_fiber, fctx) = capture_foreign_context(&root).await;
    let contract = PortableContract::new("cordis.portable", "codec-v1", "phase2.stream.feed", "1.0.0", [0u8; 32])
        .expect("contract");
    let portable_svc = bind_codec_service(
        &fctx,
        &ServiceName::new("phase2.stream.feed"),
        &contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind portable StreamFeedService");
    let req_bytes = 2u32
        .encode_wire(WireCodec::Json)
        .expect("encode args")
        .to_vec();
    let resp_bytes = portable_svc
        .call("subscribe", req_bytes)
        .await
        .expect("portable subscribe(2)");
    let wire_handle = Result::<CordisStreamWireHandle, PluginError>::decode_wire(WireCodec::Json, &resp_bytes)
        .expect("decode Result<CordisStreamWireHandle, PluginError>")
        .expect("portable subscribe returned Ok");
    assert_ne!(wire_handle.rx_handle, 0);

    let mut wire_rx = CordisStreamRx::<AlignedBytes16>::from_wire_handle(
        Some(consumer_sdk.clone()),
        wire_handle,
    )
    .expect("construct wire_rx");
    let w0 = wire_rx.recv().await.expect("w0").expect("some w0");
    assert_eq!(w0.as_slice(), b"chunk-0");
    wire_rx.grant(1).expect("wire grant");
    let w1 = wire_rx.recv().await.expect("w1").expect("some w1");
    assert_eq!(w1.as_slice(), b"chunk-1");
    assert!(wire_rx.recv().await.expect("wire eof").is_none());

    provider_handle.dispose().await.expect("dispose part A/B provider");

    // Part C: Wasm -> Static streaming consumption via real WAT Wasm Component + #[cordis_service]
    let executor = WasmtimeExecutor::new().expect("create wasm executor");
    let wasm_bytes = build_item2_wasm_stream_provider_component();
    let wasm_def = WasmComponentDefinition::from_bytes("item2.wasm.feed", "item2.wasm.feed", wasm_bytes)
        .expect("valid wasm stream def")
        .with_capabilities(WasmCapabilityGrant::all_standard());
    let wasm_handle = root
        .spawn(executor.prepare_plugin(wasm_def).expect("prepare wasm feed"))
        .await
        .expect("spawn wasm feed");

    let wasm_feed = consumer_sdk
        .service::<WasmStreamFeedService>()
        .expect("resolve WasmStreamFeedService");
    let mut wasm_rx = wasm_feed.subscribe(2).await.expect("wasm subscribe");
    let wc0 = wasm_rx.recv().await.expect("wc0").expect("some wc0");
    let wc1 = wasm_rx.recv().await.expect("wc1").expect("some wc1");
    assert_eq!(wc0.as_slice(), b"wasm-chunk-0");
    assert_eq!(wc1.as_slice(), b"wasm-chunk-1");
    assert!(wasm_rx.recv().await.expect("wasm eof").is_none());
    wasm_handle.dispose().await.expect("dispose wasm feed");

    // Part D: Deterministic termination + PortableCapabilitySnapshot.streams == 0 on Fiber::restart()
    let restart_sent = Arc::new(AtomicUsize::new(0));
    let restart_provider = root
        .spawn(ClosurePlugin::prepared("item2.restart.provider", {
            let restart_sent = Arc::clone(&restart_sent);
            move |core_ctx: CoreContext| {
                let restart_sent = Arc::clone(&restart_sent);
                async move {
                    let sdk_ctx = SdkContext::from_core(core_ctx);
                    let svc = BackpressureStreamFeed {
                        ctx: sdk_ctx.clone(),
                        initial_credit: 2,
                        sent_count: restart_sent,
                        keep_open_until_restart: true,
                    };
                    let _pub = sdk_ctx
                        .provide(StreamFeedService::new(svc))
                        .expect("provide restart StreamFeedService");
                    Ok(())
                }
            }
        }))
        .await
        .expect("spawn restart provider");

    let restart_feed = consumer_sdk
        .service::<StreamFeedService>()
        .expect("resolve restart StreamFeedService");
    let mut restart_rx = restart_feed.subscribe(1).await.expect("subscribe(1)");
    let first = restart_rx.recv().await.expect("first").expect("some first");
    assert_eq!(first.as_slice(), b"chunk-0");

    let snap_open = fctx
        .portable_capability_snapshot()
        .expect("portable capability snapshot while stream is open");
    assert!(
        snap_open.streams >= 1,
        "PortableCapabilitySnapshot.streams must be >= 1 while stream is open, got {}",
        snap_open.streams
    );

    // Trigger provider Fiber::restart() while consumer is waiting on recv().
    let next_fut = tokio::spawn(async move { restart_rx.recv().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    restart_provider
        .restart()
        .await
        .expect("restart provider fiber");

    let term = tokio::time::timeout(Duration::from_secs(2), next_fut)
        .await
        .expect("stream must terminate deterministically on provider restart")
        .expect("join next_fut");
    assert!(
        matches!(term, Ok(None) | Err(_)),
        "expected deterministic stream termination after restart, got {term:?}"
    );

    let snap = fctx
        .portable_capability_snapshot()
        .expect("portable capability snapshot");
    assert_eq!(
        snap.streams, 0,
        "PortableCapabilitySnapshot.streams must be 0 after provider restart"
    );

    restart_provider.dispose().await.expect("dispose restart provider");
}

// ===========================================================================
// Item 3: Two-runtime in-memory pipe bridge using ONLY cordis-plugin-sdk APIs
// ===========================================================================

#[cordis_service(name = "bridge.calc", portable = true)]
pub trait BridgeCalc: Send + Sync + 'static {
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
    payload: AlignedBytes16,
}

struct WireRpcFrame {
    method: String,
    codec: WireCodec,
    payload: AlignedBytes16,
    reply: oneshot::Sender<PluginResult<AlignedBytes16>>,
}

const ORIGIN_FROM_A: u64 = 0xA001;
const ORIGIN_FROM_B: u64 = 0xB002;

/// Mounts the SDK-only bridge exporter on `ctx`:
/// - Forwards `"ns/"` wire events (excluding those already tagged with `ignore_origin`)
///   to `event_tx`.
/// - Optionally serves incoming RPC frames from `rpc_rx` against `BridgeCalcService`.
fn mount_bridge_export(
    ctx: &SdkContext,
    ignore_origin: u64,
    event_tx: mpsc::UnboundedSender<WireEventFrame>,
    rpc_rx: Option<mpsc::UnboundedReceiver<WireRpcFrame>>,
) {
    ctx.on_wire_prefix_with(
        "ns/",
        ListenerOptions::default(),
        CODEC_MASK_ALL_RUST,
        move |name, codec_tag, payload, origin_tag| {
            let event_tx = event_tx.clone();
            async move {
                if origin_tag == Some(ignore_origin) {
                    return Ok(());
                }
                let _ = event_tx.send(WireEventFrame {
                    name,
                    codec: abi_tag_to_wire_codec(codec_tag),
                    payload,
                });
                Ok(())
            }
        },
    )
    .expect("register prefix wire listener");

    if let Some(mut rx) = rpc_rx {
        let ctx_clone = ctx.clone();
        let _ = ctx.spawn_task(async move {
            while let Some(req) = rx.recv().await {
                let res = match ctx_clone.service::<BridgeCalcService>() {
                    Ok(svc) => {
                        if req.method == "add" {
                            match <(i32, i32)>::decode_wire(req.codec, req.payload.as_slice()) {
                                Ok((a, b)) => svc.add(a, b).await.encode_wire(req.codec),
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

/// Mounts the SDK-only bridge importer on `ctx`:
/// - Re-emits incoming `WireEventFrame`s with `stamp_origin` so the remote
///   exporter never echoes them back.
/// - Optionally publishes `"bridge.calc"` dynamically via
///   `ctx.provide_dynamic_portable_service(...)` forwarding calls to `rpc_tx`.
fn mount_bridge_import(
    ctx: &SdkContext,
    stamp_origin: u64,
    mut event_rx: mpsc::UnboundedReceiver<WireEventFrame>,
    rpc_tx: Option<mpsc::UnboundedSender<WireRpcFrame>>,
) -> Option<cordis_plugin_sdk::DynamicServicePublicationHandle> {
    let ctx_ev = ctx.clone();
    let _ = ctx.spawn_task(async move {
        while let Some(frame) = event_rx.recv().await {
            let _ = ctx_ev
                .emit_wire_tagged(&frame.name, false, frame.codec, frame.payload, Some(stamp_origin))
                .await;
        }
    });

    rpc_tx.map(|rpc_tx| {
        ctx.provide_dynamic_portable_service(
            "bridge.calc",
            CODEC_MASK_ALL_RUST,
            move |codec_tag, method, payload| {
                let rpc_tx = rpc_tx.clone();
                let codec = abi_tag_to_wire_codec(codec_tag);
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
        .expect("publish dynamic portable bridge.calc")
    })
}

#[tokio::test]
async fn item3_two_runtime_bridge_service_events_and_origin_tag_loop_guard() {
    let runtime_a = CoreContext::new();
    let runtime_b = CoreContext::new();
    let _bridge_a = install_native_bridge(&runtime_a).expect("install bridge A");
    let _bridge_b = install_native_bridge(&runtime_b).expect("install bridge B");

    let (ev_a_to_b_tx, ev_a_to_b_rx) = mpsc::unbounded_channel();
    let (ev_b_to_a_tx, ev_b_to_a_rx) = mpsc::unbounded_channel();
    let (rpc_b_to_a_tx, rpc_b_to_a_rx) = mpsc::unbounded_channel();

    let a_observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let b_observed = Arc::new(Mutex::new(Vec::<String>::new()));

    // Runtime A: static #[cordis_service] + BridgeExport + BridgeImport + local observer
    let _fiber_a = runtime_a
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
                    let ctx = SdkContext::from_core(core_ctx);
                    let _pub = ctx
                        .provide(BridgeCalcService::new(BridgeCalcImpl))
                        .expect("provide BridgeCalc on A");
                    ctx.on_wire_prefix_with(
                        "ns/",
                        ListenerOptions::default(),
                        CODEC_MASK_ALL_RUST,
                        move |name, _codec, _payload, _origin| {
                            let a_observed = Arc::clone(&a_observed);
                            async move {
                                a_observed.lock().push(name);
                                Ok(())
                            }
                        },
                    )
                    .expect("observe ns/ on A");
                    mount_bridge_export(
                        &ctx,
                        ORIGIN_FROM_B,
                        ev_a_to_b_tx,
                        rpc_b_to_a_rx.lock().take(),
                    );
                    if let Some(rx) = ev_b_to_a_rx.lock().take() {
                        mount_bridge_import(&ctx, ORIGIN_FROM_B, rx, None);
                    }
                    Ok(())
                }
            }
        }))
        .await
        .expect("spawn runtime A");

    let dyn_pub_slot = Arc::new(Mutex::new(
        None::<cordis_plugin_sdk::DynamicServicePublicationHandle>,
    ));
    // Runtime B: BridgeImport (dynamic portable service + events) + BridgeExport + local observer
    let _fiber_b = runtime_b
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
                    let ctx = SdkContext::from_core(core_ctx);
                    ctx.on_wire_prefix_with(
                        "ns/",
                        ListenerOptions::default(),
                        CODEC_MASK_ALL_RUST,
                        move |name, _codec, _payload, _origin| {
                            let b_observed = Arc::clone(&b_observed);
                            async move {
                                b_observed.lock().push(name);
                                Ok(())
                            }
                        },
                    )
                    .expect("observe ns/ on B");
                    mount_bridge_export(&ctx, ORIGIN_FROM_A, ev_b_to_a_tx, None);
                    if let Some(rx) = ev_a_to_b_rx.lock().take() {
                        *dyn_pub_slot.lock() =
                            mount_bridge_import(&ctx, ORIGIN_FROM_A, rx, Some(rpc_b_to_a_tx));
                    }
                    Ok(())
                }
            }
        }))
        .await
        .expect("spawn runtime B");

    let ctx_a = SdkContext::from_core(runtime_a.clone());
    let ctx_b = SdkContext::from_core(runtime_b.clone());

    // 1. Runtime B resolves and calls Runtime A's static #[cordis_service] across the pipe!
    let calc_b = ctx_b
        .service::<BridgeCalcService>()
        .expect("resolve bridged BridgeCalcService on B");
    assert_eq!(calc_b.add(19, 23).await.expect("add(19, 23)"), 42);

    // 2. Runtime A emits "ns/alpha" -> observed once on A and once on B (no echo loop!).
    ctx_a
        .emit_wire_tagged(
            "ns/alpha",
            false,
            WireCodec::Json,
            AlignedBytes16::from_slice(br#"{"v":1}"#),
            None,
        )
        .await
        .expect("emit ns/alpha on A");

    // 3. Runtime B emits "ns/beta" -> observed once on B and once on A (no echo loop!).
    ctx_b
        .emit_wire_tagged(
            "ns/beta",
            false,
            WireCodec::Json,
            AlignedBytes16::from_slice(br#"{"v":2}"#),
            None,
        )
        .await
        .expect("emit ns/beta on B");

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

    // 4. DynamicServicePublicationHandle::remove() must actually withdraw bridge.calc from Runtime B.
    let dyn_pub = dyn_pub_slot
        .lock()
        .take()
        .expect("captured DynamicServicePublicationHandle");
    dyn_pub
        .remove()
        .expect("remove dynamic portable bridge.calc");
    assert!(
        ctx_b.service::<BridgeCalcService>().is_err(),
        "DynamicServicePublicationHandle::remove() must withdraw bridge.calc from Runtime B"
    );
}

// ===========================================================================
// Item 5: WasmAllocationMode::Pooling 100 consecutive hibernate/rehydrate cycles
// ===========================================================================

fn build_item5_hibernatable_component() -> Vec<u8> {
    let wat_src = r#"
(component
  (import "cordis:plugin/types@0.2.0" (instance $types
    (type $d-codec (enum "rkyv" "cbor" "json" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-capability-grant (record (field "name" string) (field "scope" string)))
    (export "capability-grant" (type $i-capability-grant (eq $d-capability-grant)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-plugin-error (record (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-realm-mapping (record (field "service-name" string) (field "realm-handle" u64)))
    (export "realm-mapping" (type $i-realm-mapping (eq $d-realm-mapping)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "required-capabilities" (list $i-capability-grant))
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "realm-mapping" (type $t-realm-mapping))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.2.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))
    (export "realm-mapping" (type $h-realm-mapping (eq $t-realm-mapping)))
    (export "provide-service" (func
      (param "ctx-handle" u64)
      (param "service-name" string)
      (param "contract-id" string)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result u64 (error $h-plugin-error)))
    ))
    (export "call-service" (func
      (param "ctx-handle" u64)
      (param "service-name" string)
      (param "contract-id" string)
      (param "codec" $h-codec)
      (param "method" string)
      (param "payload" (list u8))
      (result (result $h-service-envelope (error $h-plugin-error)))
    ))
    (export "new-service-realm" (func (result (result u64 (error $h-plugin-error)))))
    (export "with-service-realms" (func
      (param "ctx-handle" u64)
      (param "mappings" (list $h-realm-mapping))
      (result (result u64 (error $h-plugin-error)))
    ))
    (export "drop-handle" (func (param "handle-kind" u8) (param "handle-id" u64)))
  ))

  (core module $mem_mod
    (memory (export "memory") 2)
    (global $bump (mut i32) (i32.const 4096))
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

  (alias export $host "provide-service" (func $f_provide))
  (alias export $host "call-service" (func $f_call))
  (alias export $host "new-service-realm" (func $f_new_realm))
  (alias export $host "with-service-realms" (func $f_with_realms))
  (alias export $host "drop-handle" (func $f_drop))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_call (canon lower (func $f_call) (memory $mem) (realloc $realloc)))
  (core func $c_new_realm (canon lower (func $f_new_realm) (memory $mem) (realloc $realloc)))
  (core func $c_with_realms (canon lower (func $f_with_realms) (memory $mem) (realloc $realloc)))
  (core func $c_drop (canon lower (func $f_drop) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide-service" (func $provide (param i64 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "call-service" (func $call (param i64 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "new-service-realm" (func $new-realm (param i32)))
    (import "host" "with-service-realms" (func $with-realms (param i64 i32 i32 i32)))
    (import "host" "drop-handle" (func $drop-handle (param i32 i64)))
    (global $rehydrated (mut i32) (i32.const 0))
    (global $activate_call_ok (mut i32) (i32.const 0))
    (global $rehydrate_isolated_ok (mut i32) (i32.const 0))

    (data (i32.const 100) "item5.pool")  ;; len 10
    (data (i32.const 120) "0.1.0")       ;; len 5
    (data (i32.const 140) "\02")         ;; codec = json (2)
    (data (i32.const 160) "pool.echo")   ;; len 9
    (data (i32.const 180) "state.v1")    ;; len 8
    (data (i32.const 200) "pool.host")   ;; len 9
    (data (i32.const 220) "ping")        ;; len 4
    (data (i32.const 240) "{}")          ;; len 2

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 1024) (i32.const 100))
      (i32.store (i32.const 1028) (i32.const 10))
      (i32.store (i32.const 1032) (i32.const 100))
      (i32.store (i32.const 1036) (i32.const 10))
      (i32.store (i32.const 1040) (i32.const 120))
      (i32.store (i32.const 1044) (i32.const 5))
      (i32.store (i32.const 1048) (i32.const 140))
      (i32.store (i32.const 1052) (i32.const 1))
      (i32.store (i32.const 1056) (i32.const 0))
      (i32.store (i32.const 1060) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "activate") (param i32 i32 i32) (result i32)
      (local $ctx1 i64)
      (call $provide (i64.const 0) (i32.const 160) (i32.const 9) (i32.const 180) (i32.const 8) (i32.const 140) (i32.const 1) (i32.const 1) (i32.const 2048))
      ;; Derive a context with empty override list (inherits root "pool.host") and populate codec_cache.
      (call $with-realms (i64.const 0) (i32.const 2104) (i32.const 0) (i32.const 2048))
      (local.set $ctx1 (i64.load (i32.const 2056)))
      (call $call (local.get $ctx1) (i32.const 200) (i32.const 9) (i32.const 200) (i32.const 9) (i32.const 2) (i32.const 220) (i32.const 4) (i32.const 240) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 0))
        (then (global.set $activate_call_ok (i32.const 1)))
      )
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "rehydrate") (result i32)
      (local $realm i64)
      (local $ctx2 i64)
      (global.set $rehydrated (i32.const 1))
      ;; Derive an isolated realm for "pool.host" on rehydrate; calling it MUST fail (no stale codec_cache collision).
      (call $new-realm (i32.const 2048))
      (local.set $realm (i64.load (i32.const 2056)))
      (i32.store (i32.const 2104) (i32.const 200))
      (i32.store (i32.const 2108) (i32.const 9))
      (i64.store (i32.const 2112) (local.get $realm))
      (call $with-realms (i64.const 0) (i32.const 2104) (i32.const 1) (i32.const 2048))
      (local.set $ctx2 (i64.load (i32.const 2056)))
      (call $call (local.get $ctx2) (i32.const 200) (i32.const 9) (i32.const 200) (i32.const 9) (i32.const 2) (i32.const 220) (i32.const 4) (i32.const 240) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 1))
        (then (global.set $rehydrate_isolated_ok (i32.const 1)))
      )
      (call $drop-handle (i32.const 3) (local.get $ctx2))
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "invoke-service") (param $cb_id i32) (param $codec i32) (param $mptr i32) (param $mlen i32) (param $pptr i32) (param $plen i32) (result i32)
      (i32.store8 (i32.const 2700) (global.get $rehydrated))
      (i32.store8 (i32.const 2701) (global.get $activate_call_ok))
      (i32.store8 (i32.const 2702) (global.get $rehydrate_isolated_ok))
      (i32.store8 (i32.const 2600) (i32.const 0))
      (i32.store8 (i32.const 2604) (i32.const 2))
      (i32.store (i32.const 2608) (local.get $mptr))
      (i32.store (i32.const 2612) (local.get $mlen))
      (i32.store (i32.const 2616) (i32.const 2700))
      (i32.store (i32.const 2620) (i32.const 3))
      (i32.const 2600)
    )

    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 2800) (i32.const 0))
      (i32.store8 (i32.const 2804) (i32.const 0))
      (i32.const 2800)
    )

    (func (export "dispose") (param i32) (result i32)
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "provide-service" (func $c_provide))
      (export "call-service" (func $c_call))
      (export "new-service-realm" (func $c_new_realm))
      (export "with-service-realms" (func $c_with_realms))
      (export "drop-handle" (func $c_drop))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc))
  )
  (func $l_rehydrate (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "rehydrate") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_service (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc))
  )
  (func $l_invoke_event (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc))
  )
  (func $l_dispose (param "reason" $t-close-reason) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc))
  )

  (instance $guest_export
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "rehydrate" (func $l_rehydrate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.2.0" (instance $guest_export))
)
"#;
    wat::parse_str(wat_src).expect("parse item5 pooling WAT")
}

#[tokio::test]
async fn item5_wasm_pooling_100_hibernate_rehydrate_cycles_zero_slot_leaks() {
    let limits = WasmResourceLimits {
        allocation_mode: WasmAllocationMode::Pooling {
            max_concurrent_instances: 4,
            max_memories: 4,
            max_tables: 4,
        },
        ..WasmResourceLimits::default()
    };
    let executor = WasmtimeExecutor::with_limits(limits).expect("create pooled WasmtimeExecutor");
    let root = CoreContext::new();
    let _native_bridge = install_native_bridge(&root).expect("install native bridge");

    // Host provides "pool.host" in root realm so Item 5 can verify derived-context
    // codec_cache isolation across hibernate/rehydrate without handle-ID collisions.
    let _host_provider = root
        .spawn(ClosurePlugin::prepared("item5.host.provider", |core_ctx: CoreContext| async move {
            let sdk = SdkContext::from_core(core_ctx);
            let _pub = sdk
                .provide_dynamic_portable_service(
                    "pool.host",
                    CODEC_MASK_ALL_RUST,
                    |_codec, _method, _payload| async move {
                        Ok(AlignedBytes16::from_slice(b"ok"))
                    },
                )
                .expect("provide pool.host");
            Ok(())
        }))
        .await
        .expect("spawn item5 host provider");

    let bytes = build_item5_hibernatable_component();
    let def = WasmComponentDefinition::from_bytes("item5.pool", "item5.pool", bytes)
        .expect("valid item5 def")
        .with_capabilities(WasmCapabilityGrant::all_standard())
        .with_hibernatable(true);

    let handle = root
        .spawn(executor.prepare_plugin(def).expect("prepare item5"))
        .await
        .expect("spawn item5");

    let (_bridge, fctx) = capture_foreign_context(&root).await;
    let contract = PortableContract::new("cordis.portable", "codec-v1", "state.v1", "1.0.0", [0u8; 32])
        .expect("contract");
    let svc = bind_codec_service(
        &fctx,
        &ServiceName::new("pool.echo"),
        &contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind pool.echo");

    // Initial call after activate -> [rehydrated=0, activate_call_ok=1, rehydrate_isolated_ok=0]
    assert_eq!(svc.call("ping", b"{}".to_vec()).await.unwrap(), vec![0, 1, 0]);
    assert_eq!(executor.derived_context_count(), 1);

    // 100 consecutive hibernate -> rehydrate cycles with pool capacity of only 4 slots!
    for cycle in 0..100 {
        let evicted = executor.hibernate_idle_plugins().await;
        assert_eq!(evicted, 1, "cycle {cycle}: expected 1 hibernated plugin");
        assert_eq!(executor.live_store_count(), 0);
        assert_eq!(executor.hibernated_plugin_count(), 1);
        assert_eq!(executor.derived_context_count(), 0);

        let resp = svc
            .call("ping", b"{}".to_vec())
            .await
            .unwrap_or_else(|e| panic!("cycle {cycle}: rehydrate call failed: {e}"));
        assert_eq!(
            resp,
            vec![1, 0, 1],
            "cycle {cycle}: expected rehydrated=1 and isolated derived context denied (no stale codec_cache hit)"
        );
        assert_eq!(executor.live_store_count(), 1);
        assert_eq!(executor.hibernated_plugin_count(), 0);
        assert_eq!(executor.derived_context_count(), 0);
    }

    handle.dispose().await.expect("dispose item5");
    assert_eq!(executor.live_store_count(), 0);
    assert_eq!(executor.hibernated_plugin_count(), 0);
    assert_eq!(executor.derived_context_count(), 0);
}
