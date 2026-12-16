//! Phase 2 Punchlist Forward / Invariant Tests:
//! - Item 1: Real WAT Wasm Component (`cordis:plugin@0.3.0`) exercising
//!   `new-service-realm`, `with-service-realms`, `with-child-scope`,
//!   `registration.unregister`, `canon resource.drop`, and
//!   `derived_context_count() == 0`.
//! - Item 2: Credit-flow-controlled streams across Static -> Static,
//!   Static -> Portable/Wire (`HostStreamRegistry` / `NativeBridgeService`),
//!   and Wasm Component `cordis:plugin@0.3.0` `stream-open`/`stream-tx`/`stream-rx`,
//!   plus deterministic termination and `streams == 0` on provider `Fiber::restart()`.
//! - Item 3: Two-runtime in-memory pipe bridge (`BridgeExport` + `BridgeImport`)
//!   with dynamic portable service forwarding, prefix wire events, and `origin_tag`
//!   echo-loop prevention.
//! - Item 5: `WasmAllocationMode::Pooling` executing 100 consecutive
//!   `activate -> hibernate -> rehydrate` cycles with zero slot leaks.

#![cfg(feature = "experimental-foreign")]
#![allow(missing_docs)]

use std::borrow::Cow;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cordis_core::codec::WireCodecMask;
use cordis_core::event::{ListenerOptions, OpaqueWirePayload};
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context as CoreContext, Plugin, PreparedPlugin};

fn standard_test_authority(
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
        cordis_plugin_abi::v1::ContainerDirs {
            data_dir: std::path::PathBuf::new(),
            cache_dir: std::path::PathBuf::new(),
            tmp_dir: std::path::PathBuf::new(),
        },
    )
    .expect("compile standard test grant");
    Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

use cordis_executor::{
    CodecId, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin, PluginExecutor,
    WasmAllocationMode, WasmComponentDefinition, WasmResourceLimits,
    WasmtimeExecutor, bind_codec_service, install_native_bridge,
};
use cordis_plugin_abi::bytes::{AbiBytes, AbiStr};
use cordis_plugin_abi::core_bridge::{
    NativeBridgeService, PortableLaneSpec, ProvideServiceRequest, UnpublishFn, WireStreamRxOps,
};
use cordis_plugin_abi::future::AbiFuture;
use cordis_plugin_abi::stabby_v1::{AbiEnvelope, AbiOwnedPtr};
use cordis_plugin_abi::v1::{AbiError, AbiOutcome, CodecMask, ContractFingerprint, WireCodec};
use cordis_plugin_sdk::portable_codec::{WireResult, decode_portable, encode_portable};
use cordis_plugin_sdk::{
    AbiStreamRxHandle, Context as SdkContext, CordisStreamRx, PluginError, PluginResult,
    cordis_service,
};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

fn default_portable_contract(service_name: &str) -> PortableContract {
    PortableContract::new("cordis.portable", "codec-v1", service_name, "1.0.0", [0u8; 32])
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

type DynamicPortableHandler =
    Arc<dyn Fn(WireCodec, String, AbiBytes) -> Pin<Box<dyn Future<Output = PluginResult<AbiBytes>> + Send>> + Send + Sync>;

fn provide_dynamic_portable<F, Fut>(
    core_ctx: &CoreContext,
    service_name: &str,
    codec_mask: CodecMask,
    handler: F,
) -> UnpublishFn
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
        contract_fingerprint: ContractFingerprint(0),
        static_native: None,
        native_abi: None,
        portable: Some(PortableLaneSpec {
            codec_mask,
            state: AbiOwnedPtr::new(DynState {
                handler: Arc::new(move |codec, method, payload| Box::pin(handler(codec, method, payload))),
            }),
            dispatch: trampoline,
        }),
    };
    bridge
        .ops()
        .provide_service(core_ctx, req)
        .expect("provide dynamic portable service")
}

async fn emit_wire_tagged(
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
            false,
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

fn on_wire_prefix_tagged<F, Fut>(core_ctx: &CoreContext, prefix: &str, handler: F)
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
                let codec = WireCodec::try_from(payload.codec).unwrap_or(WireCodec::Json);
                let bytes = payload.bytes.as_slice().to_vec();
                let origin = payload.origin_tag;
                async move {
                    handler(name, codec, bytes, origin).await?;
                    Ok::<Option<OpaqueWirePayload>, PluginError>(None)
                }
            },
            ListenerOptions::default(),
        )
        .expect("register prefix wire listener");
}

// ===========================================================================
// Item 1: Wasm context-handle routing (realms + child scopes + zero leaks)
// ===========================================================================

fn build_item1_context_routing_component() -> Vec<u8> {
    let wat_src = r#"
(component
  (import "cordis:plugin/types@0.3.0" (instance $types
    (type $d-codec (enum "json" "cbor" "rkyv" "postcard"))
    (export "codec" (type $i-codec (eq $d-codec)))
    (type $d-status-code (enum
      "ok" "invalid-arg" "not-found" "permission-denied" "timeout" "cancelled"
      "backpressure-full" "quota-exceeded" "draining" "internal" "abi-mismatch"
      "unavailable" "codec-unsupported" "polled-after-completion" "codec-changed"
    ))
    (export "status-code" (type $i-status-code (eq $d-status-code)))
    (type $d-event-role (enum "observer" "responder" "mapper" "around"))
    (export "event-role" (type $i-event-role (eq $d-event-role)))
    (type $d-listener-flags (flags "global" "prepend" "once"))
    (export "listener-flags" (type $i-listener-flags (eq $d-listener-flags)))
    (type $d-close-reason (enum "dispose" "rollback" "cancel" "trap"))
    (export "close-reason" (type $i-close-reason (eq $d-close-reason)))
    (type $d-service-envelope (record (field "codec" $i-codec) (field "method" string) (field "payload" (list u8))))
    (export "service-envelope" (type $i-service-envelope (eq $d-service-envelope)))
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-plugin-error (record (field "status" $i-status-code) (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "inject" (list string))
      (field "permissions-json" string)
      (field "locales" string)
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "event-role" (type $t-event-role))
  (alias export $types "listener-flags" (type $t-listener-flags))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.3.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "event-role" (type $h-event-role (eq $t-event-role)))
    (export "listener-flags" (type $h-listener-flags (eq $t-listener-flags)))
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))

    (export "registration" (type $h-reg (sub resource)))
    (export "service-realm" (type $h-realm (sub resource)))
    (export "context" (type $h-ctx (sub resource)))

    (type $d-realm-mapping (record (field "service-name" string) (field "realm" (borrow $h-realm))))
    (export "realm-mapping" (type $h-realm-mapping (eq $d-realm-mapping)))

    (export "[method]registration.unregister" (func
      (param "self" (borrow $h-reg))
      (result (result (error $h-plugin-error)))
    ))
    (export "[method]context.provide-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" u64)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
    (export "[method]context.call-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" u64)
      (param "codec" $h-codec)
      (param "method" string)
      (param "payload" (list u8))
      (result (result $h-service-envelope (error $h-plugin-error)))
    ))
    (export "[method]context.subscribe-event" (func
      (param "self" (borrow $h-ctx))
      (param "event-name" string)
      (param "role" $h-event-role)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (param "flags" $h-listener-flags)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
    (export "[method]context.emit-event" (func
      (param "self" (borrow $h-ctx))
      (param "event-name" string)
      (param "scoped" bool)
      (param "codec" $h-codec)
      (param "payload" (list u8))
      (param "origin-tag" (option u64))
      (result (result (error $h-plugin-error)))
    ))
    (export "new-service-realm" (func (result (result (own $h-realm) (error $h-plugin-error)))))
    (export "[method]context.with-service-realms" (func
      (param "self" (borrow $h-ctx))
      (param "mappings" (list $h-realm-mapping))
      (result (result (own $h-ctx) (error $h-plugin-error)))
    ))
    (export "[method]context.with-child-scope" (func
      (param "self" (borrow $h-ctx))
      (result (result (own $h-ctx) (error $h-plugin-error)))
    ))
  ))

  (alias export $host "context" (type $t-ctx))
  (alias export $host "service-realm" (type $t-realm))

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
  (alias export $host "[method]registration.unregister" (func $f_unreg))
  (alias export $host "[method]context.call-service" (func $f_call))
  (alias export $host "[method]context.subscribe-event" (func $f_subscribe))
  (alias export $host "[method]context.emit-event" (func $f_emit))
  (alias export $host "new-service-realm" (func $f_new_realm))
  (alias export $host "[method]context.with-service-realms" (func $f_with_realms))
  (alias export $host "[method]context.with-child-scope" (func $f_with_child))

  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_unreg (canon lower (func $f_unreg) (memory $mem) (realloc $realloc)))
  (core func $c_call (canon lower (func $f_call) (memory $mem) (realloc $realloc)))
  (core func $c_subscribe (canon lower (func $f_subscribe) (memory $mem) (realloc $realloc)))
  (core func $c_emit (canon lower (func $f_emit) (memory $mem) (realloc $realloc)))
  (core func $c_new_realm (canon lower (func $f_new_realm) (memory $mem) (realloc $realloc)))
  (core func $c_with_realms (canon lower (func $f_with_realms) (memory $mem) (realloc $realloc)))
  (core func $c_with_child (canon lower (func $f_with_child) (memory $mem) (realloc $realloc)))
  (core func $c_drop_ctx (canon resource.drop $t-ctx))
  (core func $c_drop_realm (canon resource.drop $t-realm))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    ;; provide-service(ctx:i32, name_p:i32, name_l:i32, fp:i64, codecs_p:i32, codecs_l:i32, cb_id:i32, retptr:i32)
    (import "host" "provide-service" (func $provide (param i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "unregister" (func $unregister (param i32 i32)))
    ;; call-service(ctx:i32, name_p:i32, name_l:i32, fp:i64, codec:i32, m_p:i32, m_l:i32, p_p:i32, p_l:i32, retptr:i32)
    (import "host" "call-service" (func $call (param i32 i32 i32 i64 i32 i32 i32 i32 i32 i32)))
    ;; subscribe-event(ctx:i32, ev_p:i32, ev_l:i32, role:i32, codecs_p:i32, codecs_l:i32, cb_id:i32, flags:i32, retptr:i32)
    (import "host" "subscribe-event" (func $subscribe (param i32 i32 i32 i32 i32 i32 i32 i32 i32)))
    ;; emit-event(ctx:i32, ev_p:i32, ev_l:i32, scoped:i32, codec:i32, p_p:i32, p_l:i32, opt_tag:i32, opt_val:i64, retptr:i32)
    (import "host" "emit-event" (func $emit (param i32 i32 i32 i32 i32 i32 i32 i32 i64 i32)))
    (import "host" "new-service-realm" (func $new-realm (param i32)))
    (import "host" "with-service-realms" (func $with-realms (param i32 i32 i32 i32)))
    (import "host" "with-child-scope" (func $with-child (param i32 i32)))
    (import "host" "drop-ctx" (func $drop-ctx (param i32)))
    (import "host" "drop-realm" (func $drop-realm (param i32)))

    (global $ctx_a (mut i32) (i32.const 0))
    (global $ctx_b (mut i32) (i32.const 0))
    (global $child_1 (mut i32) (i32.const 0))
    (global $child_2 (mut i32) (i32.const 0))
    (global $a_ok (mut i32) (i32.const 0))
    (global $b_ok (mut i32) (i32.const 0))
    (global $child1_hits (mut i32) (i32.const 0))
    (global $child2_hits (mut i32) (i32.const 0))
    (global $ephemeral_reg (mut i32) (i32.const 0))

    (data (i32.const 100) "item1.ctx")         ;; len 9
    (data (i32.const 120) "0.1.0")             ;; len 5
    (data (i32.const 140) "\00")               ;; codec = json (0)
    (data (i32.const 160) "realm.echo")        ;; len 10
    (data (i32.const 180) "probe.verify")      ;; len 12
    (data (i32.const 200) "scope/ping")        ;; len 10
    (data (i32.const 220) "ping")              ;; len 4
    (data (i32.const 240) "from-realm-a")      ;; len 12
    (data (i32.const 280) "{}")                ;; len 2
    (data (i32.const 320) "item1.ephemeral")   ;; len 15

    (func (export "descriptor") (result i32)
      ;; 7 fields * 8 bytes = 56 bytes at 1024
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
      (i32.store (i32.const 1064) (i32.const 0))
      (i32.store (i32.const 1068) (i32.const 0))
      (i32.store (i32.const 1072) (i32.const 0))
      (i32.store (i32.const 1076) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "activate") (param $ctx i32) (param $cfg_codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (local $realm_a i32)
      (local $realm_b i32)

      ;; 1. Allocate two isolated service realms (result<own<service-realm>, plugin-error> -> tag +0, handle +4)
      (call $new-realm (i32.const 2048))
      (local.set $realm_a (i32.load (i32.const 2052)))
      (call $new-realm (i32.const 2048))
      (local.set $realm_b (i32.load (i32.const 2052)))

      ;; 2. Derive ctx_a = with-service-realms(ctx, [("realm.echo", realm_a)])
      (i32.store (i32.const 2104) (i32.const 160))
      (i32.store (i32.const 2108) (i32.const 10))
      (i32.store (i32.const 2112) (local.get $realm_a))
      (call $with-realms (local.get $ctx) (i32.const 2104) (i32.const 1) (i32.const 2048))
      (global.set $ctx_a (i32.load (i32.const 2052)))

      ;; 3. Derive ctx_b = with-service-realms(ctx, [("realm.echo", realm_b)])
      (i32.store (i32.const 2104) (i32.const 160))
      (i32.store (i32.const 2108) (i32.const 10))
      (i32.store (i32.const 2112) (local.get $realm_b))
      (call $with-realms (local.get $ctx) (i32.const 2104) (i32.const 1) (i32.const 2048))
      (global.set $ctx_b (i32.load (i32.const 2052)))

      ;; Drop temporary realm resources now that contexts hold them
      (call $drop-realm (local.get $realm_a))
      (call $drop-realm (local.get $realm_b))

      ;; 4. Call host-provided "realm.echo" on root ctx -> MUST succeed (tag == 0)
      (call $call (local.get $ctx) (i32.const 160) (i32.const 10) (i64.const 0) (i32.const 0) (i32.const 220) (i32.const 4) (i32.const 280) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 0))
        (then (global.set $a_ok (i32.const 1)))
      )

      ;; 5. Call "realm.echo" on isolated ctx_a (empty realm_a) -> MUST fail (tag == 1)
      (call $call (global.get $ctx_a) (i32.const 160) (i32.const 10) (i64.const 0) (i32.const 0) (i32.const 220) (i32.const 4) (i32.const 280) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 1))
        (then (global.set $b_ok (i32.const 1)))
      )

      ;; 6. Derive two sibling child scopes and subscribe on both
      (call $with-child (local.get $ctx) (i32.const 2048))
      (global.set $child_1 (i32.load (i32.const 2052)))
      (call $with-child (local.get $ctx) (i32.const 2048))
      (global.set $child_2 (i32.load (i32.const 2052)))

      ;; Emit a tagged event from child_1 BEFORE self-subscribing (proves origin-tag WIT wire path)
      (call $emit (global.get $child_1) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 0) (i32.const 280) (i32.const 2) (i32.const 1) (i64.const 777) (i32.const 2048))

      (call $subscribe (global.get $child_1) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 140) (i32.const 1) (i32.const 10) (i32.const 0) (i32.const 2048))
      (call $subscribe (global.get $child_2) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 140) (i32.const 1) (i32.const 20) (i32.const 0) (i32.const 2048))

      ;; 7. Provide root probe service "probe.verify" (cb=3) and ephemeral service "item1.ephemeral" (cb=4)
      (call $provide (local.get $ctx) (i32.const 180) (i32.const 12) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 3) (i32.const 2048))
      (call $provide (local.get $ctx) (i32.const 320) (i32.const 15) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 4) (i32.const 2048))
      (global.set $ephemeral_reg (i32.load (i32.const 2052)))

      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "invoke-service") (param $cb_id i32) (param $codec i32) (param $mptr i32) (param $mlen i32) (param $pptr i32) (param $plen i32) (result i32)
      (if (i32.eq (local.get $cb_id) (i32.const 4))
        (then
          (i32.store8 (i32.const 2600) (i32.const 0))
          (i32.store8 (i32.const 2604) (i32.const 0))
          (i32.store (i32.const 2608) (local.get $mptr))
          (i32.store (i32.const 2612) (local.get $mlen))
          (i32.store (i32.const 2616) (i32.const 240))
          (i32.store (i32.const 2620) (i32.const 12))
          (return (i32.const 2600))
        )
      )
      ;; cb_id == 3 ("probe.verify"):
      ;;   method[0] == 'd' (100, "drop_derived") -> drop all 4 derived contexts via canon resource.drop
      ;;   method[0] == 'u' (117, "unpublish")    -> registration.unregister(ephemeral_reg)
      (if (i32.eq (i32.load8_u (local.get $mptr)) (i32.const 100))
        (then
          (call $drop-ctx (global.get $ctx_a))
          (call $drop-ctx (global.get $ctx_b))
          (call $drop-ctx (global.get $child_1))
          (call $drop-ctx (global.get $child_2))
        )
      )
      (if (i32.eq (i32.load8_u (local.get $mptr)) (i32.const 117))
        (then
          (call $unregister (global.get $ephemeral_reg) (i32.const 2048))
        )
      )
      (i32.store8 (i32.const 2700) (global.get $a_ok))
      (i32.store8 (i32.const 2701) (global.get $b_ok))
      (i32.store8 (i32.const 2702) (global.get $child1_hits))
      (i32.store8 (i32.const 2703) (global.get $child2_hits))
      (i32.store8 (i32.const 2600) (i32.const 0))
      (i32.store8 (i32.const 2604) (i32.const 0))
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
      (export "unregister" (func $c_unreg))
      (export "call-service" (func $c_call))
      (export "subscribe-event" (func $c_subscribe))
      (export "emit-event" (func $c_emit))
      (export "new-service-realm" (func $c_new_realm))
      (export "with-service-realms" (func $c_with_realms))
      (export "with-child-scope" (func $c_with_child))
      (export "drop-ctx" (func $c_drop_ctx))
      (export "drop-realm" (func $c_drop_realm))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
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
    (export "context" (type $t-ctx))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.3.0" (instance $guest_export))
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
                    let _pub = provide_dynamic_portable(
                        &core_ctx,
                        "realm.echo",
                        CodecMask::ALL,
                        |_codec, _method, _payload| async move {
                            Ok(AbiBytes::from_slice(b"from-root"))
                        },
                    );
                    on_wire_prefix_tagged(
                        &core_ctx,
                        "scope/",
                        move |_name, _codec, _payload, origin| {
                            let seen_origin = Arc::clone(&seen_origin);
                            async move {
                                *seen_origin.lock() = Some(origin);
                                Ok(())
                            }
                        },
                    );
                    Ok(())
                }
            }
        }))
        .await
        .expect("spawn host provider");

    let bytes = build_item1_context_routing_component();
    let def = WasmComponentDefinition::from_bytes("item1.ctx", "item1.ctx", bytes)
        .expect("valid item1 component")
        .with_authority(standard_test_authority("item1.ctx", &[]));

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
    emit_wire_tagged(&root, "scope/ping", WireCodec::Json, b"{}".to_vec(), None).await;

    let (_bridge, fctx) = capture_foreign_context(&root).await;
    let probe = bind_codec_service(
        &fctx,
        &ServiceName::new("probe.verify"),
        &default_portable_contract("probe.verify"),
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

    // Verify `item1.ephemeral` is live before unpublish, then withdraw via WIT `registration.unregister`.
    let ephemeral_contract = default_portable_contract("item1.ephemeral");
    let ephemeral = bind_codec_service(
        &fctx,
        &ServiceName::new("item1.ephemeral"),
        &ephemeral_contract,
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind item1.ephemeral before unpublish");
    assert_eq!(
        ephemeral
            .call("ping", b"{}".to_vec())
            .await
            .expect("call ephemeral"),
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
            &ephemeral_contract,
            &CodecSet::new([CodecId::Json]),
        )
        .await
        .is_err(),
        "registration.unregister must actually withdraw item1.ephemeral from the service registry"
    );

    // Drop all 4 derived context resources via `canon resource.drop` and assert zero leaks.
    let _ = probe
        .call("drop_derived", b"{}".to_vec())
        .await
        .expect("drop_derived");
    assert_eq!(
        executor.derived_context_count(),
        0,
        "derived_context_count must drop to 0 after explicit resource.drop"
    );

    handle.dispose().await.expect("dispose item1");
    assert_eq!(executor.derived_context_count(), 0);
    assert_eq!(executor.live_store_count(), 0);
}

// ===========================================================================
// Item 2: CordisStreamTx/Rx cross-ABI, backpressure, and Fiber::restart()
// ===========================================================================

#[cordis_service(name = "phase2.stream.feed")]
pub trait StreamFeed: Send + Sync + 'static {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>>;
}

#[derive(Clone)]
struct BackpressureStreamFeed {
    ctx: SdkContext,
    initial_credit: NonZeroU32,
    sent_count: Arc<AtomicUsize>,
    keep_open_until_restart: bool,
}

impl StreamFeed for BackpressureStreamFeed {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>> {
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

struct BridgedVecStreamRx {
    rx: Arc<CordisStreamRx<Vec<u8>>>,
}

impl WireStreamRxOps for BridgedVecStreamRx {
    fn recv_wire(&self, preferred_codec: WireCodec) -> AbiFuture<cordis_plugin_abi::stabby_v1::stabby::option::Option<AbiEnvelope>> {
        let rx = Arc::clone(&self.rx);
        AbiFuture::new(async move {
            match rx.recv().await {
                Ok(Some(bytes)) => match encode_portable(preferred_codec, &bytes) {
                    Ok(encoded) => AbiOutcome::Ok(
                        cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                            AbiEnvelope::new(preferred_codec, encoded),
                        ),
                    ),
                    Err(e) => AbiOutcome::Err(e.to_abi_error()),
                },
                Ok(None) => AbiOutcome::Ok(cordis_plugin_abi::stabby_v1::stabby::option::Option::None()),
                Err(e) => AbiOutcome::Err(e.to_abi_error()),
            }
        })
    }

    fn grant(&self, credit: u32) -> Result<(), AbiError> {
        let nz = NonZeroU32::new(credit).ok_or_else(|| AbiError::invalid_arg("credit must be > 0"))?;
        self.rx.grant(nz).map_err(|e| e.to_abi_error())
    }

    fn close(&self) -> Result<(), AbiError> {
        Ok(())
    }
}

#[cordis_service(name = "phase2.portable.feed", portable = true)]
pub trait PortableStreamFeed: Send + Sync + 'static {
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

#[cordis_service(name = "phase2.wasm.feed", portable = true)]
pub trait WasmStreamFeed: Send + Sync + 'static {
    async fn subscribe(&self, count: u32) -> PluginResult<Vec<String>>;
}

fn build_item2_wasm_stream_provider_component() -> Vec<u8> {
    let wat_src = r#"
(component
  (import "cordis:plugin/types@0.3.0" (instance $types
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
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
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
      (field "permissions-json" string)
      (field "locales" string)
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "stream-frame" (type $t-stream-frame))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.3.0" (instance $host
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
      (param "contract-fingerprint" u64)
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
    (import "host" "provide-service" (func $provide (param i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "stream-open" (func $stream-open (param i32 i32 i32)))
    (import "host" "stream-send" (func $stream-send (param i32 i32 i32 i32 i32)))
    (import "host" "tx-close" (func $tx-close (param i32 i32)))
    (import "host" "stream-recv" (func $stream-recv (param i32 i32)))
    (import "host" "rx-close" (func $rx-close (param i32 i32)))
    (import "host" "drop-tx" (func $drop-tx (param i32)))
    (import "host" "drop-rx" (func $drop-rx (param i32)))

    (global $root_ctx (mut i32) (i32.const 0))

    (data (i32.const 100) "item2.wasm.feed")  ;; len 15
    (data (i32.const 120) "0.1.0")            ;; len 5
    (data (i32.const 140) "\00")              ;; codec = json (0)
    (data (i32.const 160) "phase2.wasm.feed") ;; len 16
    (data (i32.const 200) "wasm-chunk-0")     ;; len 12
    (data (i32.const 220) "wasm-chunk-1")     ;; len 12
    (data (i32.const 260) "{\"Ok\":[\"")      ;; len 8
    (data (i32.const 272) "\",\"")            ;; len 3
    (data (i32.const 280) "\"]}")             ;; len 3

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
      (i32.const 1024)
    )

    (func (export "activate") (param $ctx i32) (param $cfg_codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (global.set $root_ctx (local.get $ctx))
      (call $provide (local.get $ctx) (i32.const 160) (i32.const 16) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 1) (i32.const 2048))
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

      ;; stream-open(root_ctx, initial_credit = 2) -> result<stream-pair, plugin-error> at 2048 (tag +0, tx +4, rx +8)
      (call $stream-open (global.get $root_ctx) (i32.const 2) (i32.const 2048))
      (local.set $tx (i32.load (i32.const 2052)))
      (local.set $rx (i32.load (i32.const 2056)))

      ;; Push two frames (codec = json = 0) and close tx
      (call $stream-send (local.get $tx) (i32.const 0) (i32.const 200) (i32.const 12) (i32.const 2100))
      (call $stream-send (local.get $tx) (i32.const 0) (i32.const 220) (i32.const 12) (i32.const 2100))
      (call $tx-close (local.get $tx) (i32.const 2100))
      (call $drop-tx (local.get $tx))

      ;; Recv frame 0: result<option<stream-frame>, plugin-error>
      ;;   offset 0: result tag (0=ok)
      ;;   offset 4: option tag (1=some)
      ;;   offset 8: codec (u8)
      ;;   offset 12: payload ptr
      ;;   offset 16: payload len
      (call $stream-recv (local.get $rx) (i32.const 2200))
      (local.set $f0_ptr (i32.load (i32.const 2212)))
      (local.set $f0_len (i32.load (i32.const 2216)))

      ;; Recv frame 1
      (call $stream-recv (local.get $rx) (i32.const 2240))
      (local.set $f1_ptr (i32.load (i32.const 2252)))
      (local.set $f1_len (i32.load (i32.const 2256)))

      ;; Recv EOF (option tag == 0)
      (call $stream-recv (local.get $rx) (i32.const 2280))
      (call $rx-close (local.get $rx) (i32.const 2100))
      (call $drop-rx (local.get $rx))

      ;; Build WireResult<Vec<String>> JSON at 3000: {"Ok":["<f0>","<f1>"]}
      (memory.copy (i32.const 3000) (i32.const 260) (i32.const 8))
      (local.set $pos (i32.const 3008))
      (memory.copy (local.get $pos) (local.get $f0_ptr) (local.get $f0_len))
      (local.set $pos (i32.add (local.get $pos) (local.get $f0_len)))
      (memory.copy (local.get $pos) (i32.const 272) (i32.const 3))
      (local.set $pos (i32.add (local.get $pos) (i32.const 3)))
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
    (export "context" (type $t-ctx))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.3.0" (instance $guest_export))
)
"#;
    wat::parse_str(wat_src).expect("parse item2 wasm stream provider WAT")
}

#[tokio::test]
async fn item2_cordis_stream_cross_abi_backpressure_and_restart_cleanup() {
    let root = CoreContext::new();
    let _native_bridge = install_native_bridge(&root).expect("install native bridge");
    let bridge_svc = root
        .try_service::<NativeBridgeService>()
        .expect("NativeBridgeService installed");

    // Part A: Static -> Static (Native lane) with credit backpressure (initial_credit = 1)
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
    rx.grant(NonZeroU32::new(1).unwrap()).expect("grant 1");
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(sent_count.load(Ordering::SeqCst), 2);
    let c1 = rx.recv().await.expect("recv c1").expect("some c1");
    assert_eq!(c1.as_slice(), b"chunk-1");

    // Grant 1 more credit -> chunk-2 arrives, then EOF.
    rx.grant(NonZeroU32::new(1).unwrap()).expect("grant 1");
    let c2 = rx.recv().await.expect("recv c2").expect("some c2");
    assert_eq!(c2.as_slice(), b"chunk-2");
    assert!(rx.recv().await.expect("eof").is_none());

    // Part B: Static -> Portable/Wire (HostStreamRegistry codec lane)
    let (_bridge_fiber, fctx) = capture_foreign_context(&root).await;
    let portable_svc = bind_codec_service(
        &fctx,
        &ServiceName::new("phase2.portable.feed"),
        &default_portable_contract("phase2.portable.feed"),
        &CodecSet::new([CodecId::Json]),
    )
    .await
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
        decode_portable(WireCodec::Json, &AbiBytes::from_vec(resp_bytes)).expect("decode WireResult<AbiStreamRxHandle>");
    let wire_handle = match wire_res {
        WireResult::Ok(h) => h,
        WireResult::Err(e) => panic!("portable subscribe returned Err: {e}"),
    };
    assert_ne!(wire_handle.rx_handle, 0);

    let w0_env = match bridge_svc.ops().stream_recv(&root, wire_handle.rx_handle).await {
        AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).expect("some w0"),
        other => panic!("unexpected stream_recv outcome: {other:?}"),
    };
    let w0: Vec<u8> = decode_portable(w0_env.codec, &w0_env.payload).expect("decode w0");
    assert_eq!(w0.as_slice(), b"chunk-0");

    bridge_svc
        .ops()
        .stream_grant(&root, wire_handle.rx_handle, 1)
        .expect("wire grant");
    let w1_env = match bridge_svc.ops().stream_recv(&root, wire_handle.rx_handle).await {
        AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).expect("some w1"),
        other => panic!("unexpected stream_recv outcome: {other:?}"),
    };
    let w1: Vec<u8> = decode_portable(w1_env.codec, &w1_env.payload).expect("decode w1");
    assert_eq!(w1.as_slice(), b"chunk-1");

    let eof = match bridge_svc.ops().stream_recv(&root, wire_handle.rx_handle).await {
        AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt),
        other => panic!("unexpected stream_recv eof outcome: {other:?}"),
    };
    assert!(eof.is_none(), "expected wire stream EOF");
    let _ = bridge_svc.ops().stream_close(&root, wire_handle.rx_handle);

    provider_handle
        .dispose()
        .await
        .expect("dispose part A/B provider");

    // Part C: Wasm Component `cordis:plugin@0.3.0` stream-open / send / recv / close
    let executor = WasmtimeExecutor::new().expect("create wasm executor");
    let wasm_bytes = build_item2_wasm_stream_provider_component();
    let wasm_def =
        WasmComponentDefinition::from_bytes("item2.wasm.feed", "item2.wasm.feed", wasm_bytes)
            .expect("valid wasm stream def")
            .with_authority(standard_test_authority("item2.wasm.feed", &[]));
    let wasm_handle = root
        .spawn(executor.prepare_plugin(wasm_def).expect("prepare wasm feed"))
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

    // Part D: Deterministic termination + PortableCapabilitySnapshot.streams == 0 on Fiber::restart()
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
    let first_env = match bridge_svc.ops().stream_recv(&root, restart_handle.rx_handle).await {
        AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).expect("some first"),
        other => panic!("unexpected first stream_recv outcome: {other:?}"),
    };
    let first: Vec<u8> = decode_portable(first_env.codec, &first_env.payload).expect("decode first");
    assert_eq!(first.as_slice(), b"chunk-0");

    let snap_open = fctx
        .portable_capability_snapshot()
        .expect("portable capability snapshot while stream is open");
    assert!(
        snap_open.streams >= 1,
        "PortableCapabilitySnapshot.streams must be >= 1 while stream is open, got {}",
        snap_open.streams
    );

    // Trigger provider Fiber::restart() while consumer is waiting on stream_recv().
    let root_for_wait = root.clone();
    let bridge_for_wait = Arc::clone(&bridge_svc);
    let rx_id = restart_handle.rx_handle;
    let next_fut = tokio::spawn(async move {
        bridge_for_wait.ops().stream_recv(&root_for_wait, rx_id).await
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
}

// ===========================================================================
// Item 3: Two-runtime in-memory pipe bridge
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
) -> Option<UnpublishFn> {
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

    let dyn_pub_slot = Arc::new(Mutex::new(None::<UnpublishFn>));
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
                        *dyn_pub_slot.lock() =
                            mount_bridge_import(&core_ctx, &ctx, ORIGIN_FROM_A, rx, Some(rpc_b_to_a_tx));
                    }
                    Ok(())
                }
            }
        }))
        .await
        .expect("spawn runtime B");

    let ctx_b = SdkContext::from_core(runtime_b.clone());

    // 1. Runtime B resolves and calls Runtime A's static #[cordis_service] across the pipe!
    let calc_b = ctx_b
        .service::<BridgeCalcService>()
        .expect("resolve bridged BridgeCalcService on B");
    assert_eq!(calc_b.add(19, 23).await.expect("add(19, 23)"), 42);

    // 2. Runtime A emits "ns/alpha" -> observed once on A and once on B (no echo loop!).
    emit_wire_tagged(
        &runtime_a,
        "ns/alpha",
        WireCodec::Json,
        br#"{"v":1}"#.to_vec(),
        None,
    )
    .await;

    // 3. Runtime B emits "ns/beta" -> observed once on B and once on A (no echo loop!).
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

    // 4. UnpublishFn must actually withdraw bridge.calc from Runtime B.
    let dyn_unpub = dyn_pub_slot
        .lock()
        .take()
        .expect("captured UnpublishFn");
    dyn_unpub().expect("remove dynamic portable bridge.calc");
    assert!(
        ctx_b.service::<BridgeCalcService>().is_err(),
        "UnpublishFn must withdraw bridge.calc from Runtime B"
    );
}

// ===========================================================================
// Item 5: WasmAllocationMode::Pooling 100 consecutive hibernate/rehydrate cycles
// ===========================================================================

fn build_item5_hibernatable_component() -> Vec<u8> {
    let wat_src = r#"
(component
  (import "cordis:plugin/types@0.3.0" (instance $types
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
    (type $d-event-envelope (record (field "codec" $i-codec) (field "event-name" string) (field "payload" (list u8))))
    (export "event-envelope" (type $i-event-envelope (eq $d-event-envelope)))
    (type $d-plugin-error (record (field "status" $i-status-code) (field "code" string) (field "message" string)))
    (export "plugin-error" (type $i-plugin-error (eq $d-plugin-error)))
    (type $d-plugin-descriptor (record
      (field "id" string)
      (field "name" string)
      (field "version" string)
      (field "codecs" (list $i-codec))
      (field "inject" (list string))
      (field "permissions-json" string)
      (field "locales" string)
    ))
    (export "plugin-descriptor" (type $i-plugin-descriptor (eq $d-plugin-descriptor)))
  ))

  (alias export $types "codec" (type $t-codec))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.3.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))

    (export "registration" (type $h-reg (sub resource)))
    (export "service-realm" (type $h-realm (sub resource)))
    (export "context" (type $h-ctx (sub resource)))

    (type $d-realm-mapping (record (field "service-name" string) (field "realm" (borrow $h-realm))))
    (export "realm-mapping" (type $h-realm-mapping (eq $d-realm-mapping)))

    (export "[method]context.provide-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" u64)
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
    (export "[method]context.call-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" u64)
      (param "codec" $h-codec)
      (param "method" string)
      (param "payload" (list u8))
      (result (result $h-service-envelope (error $h-plugin-error)))
    ))
    (export "[method]context.with-service-realms" (func
      (param "self" (borrow $h-ctx))
      (param "mappings" (list $h-realm-mapping))
      (result (result (own $h-ctx) (error $h-plugin-error)))
    ))
  ))

  (alias export $host "context" (type $t-ctx))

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

  (alias export $host "[method]context.provide-service" (func $f_provide))
  (alias export $host "[method]context.call-service" (func $f_call))
  (alias export $host "[method]context.with-service-realms" (func $f_with_realms))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_call (canon lower (func $f_call) (memory $mem) (realloc $realloc)))
  (core func $c_with_realms (canon lower (func $f_with_realms) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide-service" (func $provide (param i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "call-service" (func $call (param i32 i32 i32 i64 i32 i32 i32 i32 i32 i32)))
    (import "host" "with-service-realms" (func $with-realms (param i32 i32 i32 i32)))

    (global $rehydrated (mut i32) (i32.const 0))
    (global $activate_call_ok (mut i32) (i32.const 0))

    (data (i32.const 100) "item5.pool")  ;; len 10
    (data (i32.const 120) "0.1.0")       ;; len 5
    (data (i32.const 140) "\00")         ;; codec = json (0)
    (data (i32.const 160) "pool.echo")   ;; len 9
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
      (i32.store (i32.const 1064) (i32.const 0))
      (i32.store (i32.const 1068) (i32.const 0))
      (i32.store (i32.const 1072) (i32.const 0))
      (i32.store (i32.const 1076) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "activate") (param $ctx i32) (param i32) (param i32) (param i32) (result i32)
      (local $ctx1 i32)
      (call $provide (local.get $ctx) (i32.const 160) (i32.const 9) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 1) (i32.const 2048))
      ;; Derive a context with empty override list (inherits root "pool.host") and call it.
      (call $with-realms (local.get $ctx) (i32.const 2104) (i32.const 0) (i32.const 2048))
      (local.set $ctx1 (i32.load (i32.const 2052)))
      (call $call (local.get $ctx1) (i32.const 200) (i32.const 9) (i64.const 0) (i32.const 0) (i32.const 220) (i32.const 4) (i32.const 240) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 0))
        (then (global.set $activate_call_ok (i32.const 1)))
      )
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "rehydrate") (result i32)
      (global.set $rehydrated (i32.const 1))
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "invoke-service") (param $cb_id i32) (param $codec i32) (param $mptr i32) (param $mlen i32) (param $pptr i32) (param $plen i32) (result i32)
      (i32.store8 (i32.const 2700) (global.get $rehydrated))
      (i32.store8 (i32.const 2701) (global.get $activate_call_ok))
      (i32.store8 (i32.const 2600) (i32.const 0))
      (i32.store8 (i32.const 2604) (i32.const 0))
      (i32.store (i32.const 2608) (local.get $mptr))
      (i32.store (i32.const 2612) (local.get $mlen))
      (i32.store (i32.const 2616) (i32.const 2700))
      (i32.store (i32.const 2620) (i32.const 2))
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
      (export "with-service-realms" (func $c_with_realms))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc))
  )
  (func $l_activate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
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
    (export "context" (type $t-ctx))
    (export "descriptor" (func $l_descriptor))
    (export "activate" (func $l_activate))
    (export "rehydrate" (func $l_rehydrate))
    (export "invoke-service" (func $l_invoke_service))
    (export "invoke-event" (func $l_invoke_event))
    (export "dispose" (func $l_dispose))
  )
  (export "cordis:plugin/guest@0.3.0" (instance $guest_export))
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
    // cleanup across hibernate/rehydrate.
    let _host_provider = root
        .spawn(ClosurePlugin::prepared(
            "item5.host.provider",
            |core_ctx: CoreContext| async move {
                let _pub = provide_dynamic_portable(
                    &core_ctx,
                    "pool.host",
                    CodecMask::ALL,
                    |_codec, _method, _payload| async move { Ok(AbiBytes::from_slice(b"ok")) },
                );
                Ok(())
            },
        ))
        .await
        .expect("spawn item5 host provider");

    let bytes = build_item5_hibernatable_component();
    let def = WasmComponentDefinition::from_bytes("item5.pool", "item5.pool", bytes)
        .expect("valid item5 def")
        .with_authority(standard_test_authority("item5.pool", &[]))
        .with_hibernatable(true);

    let handle = root
        .spawn(executor.prepare_plugin(def).expect("prepare item5"))
        .await
        .expect("spawn item5");

    let (_bridge, fctx) = capture_foreign_context(&root).await;
    let svc = bind_codec_service(
        &fctx,
        &ServiceName::new("pool.echo"),
        &default_portable_contract("pool.echo"),
        &CodecSet::new([CodecId::Json]),
    )
    .await
    .expect("bind pool.echo");

    // Initial call after activate -> [rehydrated=0, activate_call_ok=1]
    assert_eq!(svc.call("ping", b"{}".to_vec()).await.unwrap(), vec![0, 1]);
    assert_eq!(executor.derived_context_count(), 1);

    // 100 consecutive hibernate -> rehydrate cycles with pool capacity of only 4 slots!
    for cycle in 0..100 {
        let evicted = executor.hibernate_idle_plugins(Duration::ZERO).await;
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
            vec![1, 0],
            "cycle {cycle}: expected rehydrated=1 after hibernate -> rehydrate"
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


// ===========================================================================
// End-to-End SDK Facade Wiring:
// - sdk::Context::on_portable / on_archived / on_wire_prefix / waterfall_portable
// - sdk::Context::provide_dynamic_portable
// - #[cordis_service(portable = true)] returning CordisStreamRx<Vec<u8>> directly
// - CordisStreamRx::recv_archived zero-copy reception
// ===========================================================================

#[cordis_service(name = "phase2.portable.direct_stream", portable = true)]
pub trait DirectPortableStreamFeed: Send + Sync + 'static {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>>;
}

#[derive(Clone)]
struct DirectPortableStreamFeedImpl {
    inner: BackpressureStreamFeed,
}

impl DirectPortableStreamFeed for DirectPortableStreamFeedImpl {
    async fn subscribe(&self, count: u32) -> PluginResult<CordisStreamRx<Vec<u8>>> {
        self.inner.subscribe(count).await
    }
}

#[cordis_service(name = "phase2.dynamic.echo", portable = true)]
pub trait DynamicEchoContract: Send + Sync + 'static {
    async fn echo(&self, msg: String) -> PluginResult<String>;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sdk_context_portable_events_dynamic_service_and_direct_stream_return() {
    let root = CoreContext::new();
    let _bridge_reg = install_native_bridge(&root);

    let sdk_ctx = SdkContext::from_core(root.clone());

    // 1. on_portable + on_archived + on_wire_prefix + emit_portable
    let portable_seen = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let archived_seen = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let prefix_seen = Arc::new(parking_lot::Mutex::new(Vec::<(String, WireCodec)>::new()));

    let p_seen = Arc::clone(&portable_seen);
    let _sub_p = sdk_ctx
        .on_portable::<String, _, _>("sdk.demo/ping", CodecMask::ALL, move |val| {
            let p_seen = Arc::clone(&p_seen);
            async move {
                p_seen.lock().push(val);
                Ok(())
            }
        })
        .expect("on_portable");

    let a_seen = Arc::clone(&archived_seen);
    let _sub_a = sdk_ctx
        .on_archived::<String, _, _>("sdk.demo/ping", move |view| {
            let a_seen = Arc::clone(&a_seen);
            async move {
                a_seen.lock().push(view.as_str().to_owned());
                Ok(())
            }
        })
        .expect("on_archived");

    let x_seen = Arc::clone(&prefix_seen);
    let _sub_x = sdk_ctx
        .on_wire_prefix("sdk.demo/", CodecMask::ALL, move |name, codec, _payload, _origin| {
            let x_seen = Arc::clone(&x_seen);
            async move {
                x_seen.lock().push((name, codec));
                Ok(())
            }
        })
        .expect("on_wire_prefix");

    sdk_ctx
        .emit_portable(
            "sdk.demo/ping",
            cordis_core::event::Routing::Unscoped,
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

    // 2. waterfall_portable (identity pass-through with no mappers)
    let wf_out = sdk_ctx
        .waterfall_portable(
            "sdk.demo/waterfall",
            cordis_core::event::Routing::Unscoped,
            &42u64,
            CodecMask::ALL,
        )
        .await
        .expect("waterfall_portable");
    assert_eq!(wf_out, 42u64);

    // 3. provide_dynamic_portable consumed through typed #[cordis_service(portable = true)] proxy
    let dyn_handle = sdk_ctx
        .provide_dynamic_portable("phase2.dynamic.echo", CodecMask::ALL, |method, codec, payload| async move {
            assert_eq!(method, "echo");
            let (msg,): (String,) = cordis_plugin_sdk::decode_portable(codec, &payload)?;
            let wire = cordis_plugin_sdk::WireResult::<String, PluginError>::Ok(format!("dyn:{msg}"));
            cordis_plugin_sdk::encode_portable(codec, &wire)
        })
        .expect("provide_dynamic_portable");

    let echo_proxy: Arc<DynamicEchoContractService> = sdk_ctx
        .service::<DynamicEchoContractService>()
        .expect("resolve dynamic portable service via typed proxy");
    let echoed = echo_proxy.echo("ping".to_owned()).await.expect("echo call");
    assert_eq!(echoed, "dyn:ping");
    dyn_handle.remove().expect("unpublish dynamic service");

    // 4. #[cordis_service(portable = true)] returning CordisStreamRx<Vec<u8>> directly
    //    exercised across the portable wire lane (not local fast path) + recv_archived()!
    let sent_count = Arc::new(AtomicUsize::new(0));
    let feed_impl = DirectPortableStreamFeedImpl {
        inner: BackpressureStreamFeed {
            ctx: sdk_ctx.clone(),
            initial_credit: NonZeroU32::new(4).unwrap(),
            sent_count: Arc::clone(&sent_count),
            keep_open_until_restart: false,
        },
    };
    let _pub_feed = sdk_ctx
        .provide(DirectPortableStreamFeedService::new(feed_impl))
        .expect("provide DirectPortableStreamFeedService");

    // Force portable wire invocation by constructing the client proxy over
    // the host NativeBridgeService (simulating a cross-ABI caller).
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
            let mask = self.bridge.ops().portable_service_codec_mask(&self.core_ctx, service);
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
        ) -> cordis_plugin_sdk::BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>> {
            let fut = self.bridge.ops().call_portable(&self.core_ctx, service, fp, codec, method, payload);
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

    let portable_proxy = <DirectPortableStreamFeedService as cordis_plugin_sdk::CordisService>::from_portable(Arc::new(
        ForcedPortableTransport {
            core_ctx: root.clone(),
            bridge: Arc::clone(&bridge),
        },
    ));
    let rx = portable_proxy.expect("portable proxy").subscribe(3).await.expect("portable direct CordisStreamRx call");
    // Item 0 via zero-copy recv_archived()
    let view0 = rx.recv_archived().await.expect("recv_archived 0").expect("item 0");
    assert_eq!(view0.as_slice(), b"chunk-0");
    // Items 1 & 2 via standard recv()
    let item1 = rx.recv().await.expect("recv 1").expect("item 1");
    assert_eq!(item1, b"chunk-1");
    let item2 = rx.recv().await.expect("recv 2").expect("item 2");
    assert_eq!(item2, b"chunk-2");
    assert!(rx.recv().await.expect("eof").is_none());
}
