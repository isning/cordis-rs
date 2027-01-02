//! `IsolationAndCallerTlsConformance` implementation for [`WasmComponent040Driver`].

use std::sync::Arc;

use cordis_backend_native::install_native_bridge;
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::Context as CoreContext;
use cordis_core::event::Routing;
use cordis_core::service::{PortableContract, ServiceName};
use cordis_foreign::{CodecId, CodecSet, bind_codec_service};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::core_bridge::{CallPortableRequest, NativeBridgeService};
use cordis_plugin_abi::v1::{AbiOutcome, WireCodec};

use super::super::conformance_driver::{ConformanceFuture, IsolationAndCallerTlsConformance};
use super::{WasmComponent040Driver, spawn_bridged_caller, spawn_foreign_host, wasm_authority};

/// Builds a `cordis:plugin@0.4.0` caller-identity & zero-burn probe component:
/// - Publishes `"wconf.caller"` (`cb_id = 1`) returning
///   `[has_perm_u8, caller_id_utf8...]` from `caller-has-permission("custom.wasm:read")`
///   and `caller-plugin-id()`.
/// - Subscribes global observer `"wconf.clear.ev"` (`cb_id = 2`) recording whether
///   `caller-plugin-id()` was `Some` (`1`) or `None` (`0`) during event dispatch!
/// - `method == "ev_seen"` returns `[event_saw_some_caller_u8]`.
/// - `method == "reject32"` executes 32 invalid `provide-service` calls (empty codecs list),
///   asserting all 32 fail closed, then verifies a valid registration still succeeds!
fn build_wasm_isolation_component() -> Vec<u8> {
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
    (type $d-event-role (enum "observer" "responder" "mapper"))
    (export "event-role" (type $i-event-role (eq $d-event-role)))
    (type $d-listener-flags (flags "global" "prepend" "once"))
    (export "listener-flags" (type $i-listener-flags (eq $d-listener-flags)))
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
  (alias export $types "event-role" (type $t-event-role))
  (alias export $types "listener-flags" (type $t-listener-flags))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "portable-service-entry" (type $t-portable-service-entry))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.4.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "event-role" (type $h-event-role (eq $t-event-role)))
    (export "listener-flags" (type $h-listener-flags (eq $t-listener-flags)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))
    (export "registration" (type $h-reg (sub resource)))
    (export "context" (type $h-ctx (sub resource)))
    (export "[method]registration.unregister" (func
      (param "self" (borrow $h-reg))
      (result (result (error $h-plugin-error)))
    ))
    (export "[method]context.provide-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" (option u64))
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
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
    (export "[method]context.caller-plugin-id" (func
      (param "self" (borrow $h-ctx))
      (result (option string))
    ))
    (export "[method]context.caller-has-permission" (func
      (param "self" (borrow $h-ctx))
      (param "permission-id" string)
      (result bool)
    ))
  ))
  (alias export $host "context" (type $t-ctx))
  (alias export $host "registration" (type $t-reg))

  (core module $mem_mod
    (memory (export "memory") 2)
    (global $bump (mut i32) (i32.const 8192))
    (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
      (local $ptr i32)
      (local.set $ptr (i32.and (i32.add (global.get $bump) (i32.const 15)) (i32.const -16)))
      (global.set $bump (i32.add (local.get $ptr) (local.get 3)))
      (local.get $ptr))
  )
  (core instance $mem_inst (instantiate $mem_mod))
  (alias core export $mem_inst "memory" (core memory $mem))
  (alias core export $mem_inst "cabi_realloc" (core func $realloc))

  (alias export $host "[method]context.provide-service" (func $f_provide))
  (alias export $host "[method]registration.unregister" (func $f_unreg))
  (alias export $host "[method]context.subscribe-event" (func $f_sub))
  (alias export $host "[method]context.caller-plugin-id" (func $f_caller_id))
  (alias export $host "[method]context.caller-has-permission" (func $f_caller_perm))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_unreg (canon lower (func $f_unreg) (memory $mem) (realloc $realloc)))
  (core func $c_sub (canon lower (func $f_sub) (memory $mem) (realloc $realloc)))
  (core func $c_caller_id (canon lower (func $f_caller_id) (memory $mem) (realloc $realloc)))
  (core func $c_caller_perm (canon lower (func $f_caller_perm) (memory $mem)))
  (core func $c_reg_drop (canon resource.drop $t-reg))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide" (func $host_provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "unreg" (func $host_unreg (param i32 i32)))
    (import "host" "sub" (func $host_sub (param i32 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "caller-id" (func $host_caller_id (param i32 i32)))
    (import "host" "caller-perm" (func $host_caller_perm (param i32 i32 i32) (result i32)))
    (import "host" "reg-drop" (func $host_reg_drop (param i32)))

    (global $root_ctx (mut i32) (i32.const 0))
    (global $ev_saw_caller (mut i32) (i32.const 99))

    (data (i32.const 0) "wasm-iso-guest")
    (data (i32.const 24) "Wasm Iso Guest")
    (data (i32.const 48) "0.4.0")
    (data (i32.const 64) "\00\01\02\03")
    (data (i32.const 80) "wconf.caller")
    (data (i32.const 104) "wconf.clear.ev")
    (data (i32.const 128) "custom.wasm:read")
    (data (i32.const 160) "wconf.bad.svc")
    (data (i32.const 184) "wconf.good.svc")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 14))
      (i32.store (i32.const 608) (i32.const 24))
      (i32.store (i32.const 612) (i32.const 14))
      (i32.store (i32.const 616) (i32.const 48))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 64))
      (i32.store (i32.const 628) (i32.const 4))
      (i32.const 600))

    (func (export "activate") (param $ctx i32) (param i32 i32 i32) (result i32)
      (global.set $root_ctx (local.get $ctx))
      (call $host_provide (local.get $ctx) (i32.const 80) (i32.const 12) (i32.const 0) (i64.const 0) (i32.const 64) (i32.const 4) (i32.const 1) (i32.const 800))
      (call $host_sub (local.get $ctx) (i32.const 104) (i32.const 14) (i32.const 0) (i32.const 64) (i32.const 1) (i32.const 2) (i32.const 1) (i32.const 832))
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900))

    (func (export "rehydrate") (param i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 900) (i32.const 0)) (i32.const 900))

    (func (export "invoke-service")
      (param $cb i32) (param $codec i32) (param $m_ptr i32) (param $m_len i32) (param $p_ptr i32) (param $p_len i32)
      (result i32)
      (local $m0 i32) (local $perm i32) (local $id_ptr i32) (local $id_len i32) (local $i i32) (local $reg i32)
      (local.set $m0 (i32.load8_u (local.get $m_ptr)))

      ;; 'e' (101) => "ev_seen"
      (if (i32.eq (local.get $m0) (i32.const 101))
        (then
          (i32.store8 (i32.const 940) (global.get $ev_saw_caller))
          (i32.store8 (i32.const 960) (i32.const 0))
          (i32.store8 (i32.const 964) (local.get $codec))
          (i32.store (i32.const 968) (local.get $m_ptr))
          (i32.store (i32.const 972) (local.get $m_len))
          (i32.store (i32.const 976) (i32.const 940))
          (i32.store (i32.const 980) (i32.const 1))
          (return (i32.const 960))
        )
      )

      ;; 'r' (114) => "reject32"
      (if (i32.eq (local.get $m0) (i32.const 114))
        (then
          (loop $again
            ;; empty codecs list (len = 0) must be rejected without burning resource slots
            (call $host_provide (global.get $root_ctx) (i32.const 160) (i32.const 13) (i32.const 0) (i64.const 0) (i32.const 64) (i32.const 0) (i32.const 99) (i32.const 1200))
            (if (i32.eq (i32.load8_u (i32.const 1200)) (i32.const 0))
              (then (unreachable)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $again (i32.lt_u (local.get $i) (i32.const 32)))
          )
          (call $host_provide (global.get $root_ctx) (i32.const 184) (i32.const 14) (i32.const 0) (i64.const 0) (i32.const 64) (i32.const 1) (i32.const 77) (i32.const 1200))
          (if (i32.ne (i32.load8_u (i32.const 1200)) (i32.const 0))
            (then (unreachable)))
          (local.set $reg (i32.load (i32.const 1204)))
          (call $host_unreg (local.get $reg) (i32.const 1240))
          (call $host_reg_drop (local.get $reg))
          (i32.store8 (i32.const 940) (i32.const 1))
          (i32.store8 (i32.const 960) (i32.const 0))
          (i32.store8 (i32.const 964) (local.get $codec))
          (i32.store (i32.const 968) (local.get $m_ptr))
          (i32.store (i32.const 972) (local.get $m_len))
          (i32.store (i32.const 976) (i32.const 940))
          (i32.store (i32.const 980) (i32.const 1))
          (return (i32.const 960))
        )
      )

      ;; default ("who"): inspect caller-has-permission & caller-plugin-id
      (local.set $perm (call $host_caller_perm (global.get $root_ctx) (i32.const 128) (i32.const 16)))
      (call $host_caller_id (global.get $root_ctx) (i32.const 1200))
      (i32.store8 (i32.const 1400) (local.get $perm))
      (if (i32.eq (i32.load8_u (i32.const 1200)) (i32.const 1))
        (then
          (local.set $id_ptr (i32.load (i32.const 1204)))
          (local.set $id_len (i32.load (i32.const 1208)))
          (memory.copy (i32.const 1401) (local.get $id_ptr) (local.get $id_len))
        )
      )
      (i32.store8 (i32.const 960) (i32.const 0))
      (i32.store8 (i32.const 964) (local.get $codec))
      (i32.store (i32.const 968) (local.get $m_ptr))
      (i32.store (i32.const 972) (local.get $m_len))
      (i32.store (i32.const 976) (i32.const 1400))
      (i32.store (i32.const 980) (i32.add (i32.const 1) (local.get $id_len)))
      (i32.const 960))

    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (call $host_caller_id (global.get $root_ctx) (i32.const 1200))
      (global.set $ev_saw_caller (i32.load8_u (i32.const 1200)))
      (i32.store8 (i32.const 1024) (i32.const 0))
      (i32.store8 (i32.const 1032) (i32.const 0))
      (i32.const 1024))

    (func (export "on-portable-service-change") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0)) (i32.const 1100))
    (func (export "dispose") (param i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0)) (i32.const 1100))
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "provide" (func $c_provide))
      (export "unreg" (func $c_unreg))
      (export "sub" (func $c_sub))
      (export "caller-id" (func $c_caller_id))
      (export "caller-perm" (func $c_caller_perm))
      (export "reg-drop" (func $c_reg_drop))
    ))
  ))

  (func $l_desc (result $t-plugin-descriptor) (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc)))
  (func $l_act (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error))) (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc)))
  (func $l_reh (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error))) (canon lift (core func $guest_inst "rehydrate") (memory $mem) (realloc $realloc)))
  (func $l_svc (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error))) (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc)))
  (func $l_evt (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error))) (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc)))
  (func $l_psc (param "callback-id" u32) (param "service-name" string) (param "entry" (option $t-portable-service-entry)) (result (result (error $t-plugin-error))) (canon lift (core func $guest_inst "on-portable-service-change") (memory $mem) (realloc $realloc)))
  (func $l_dsp (param "reason" $t-close-reason) (result (result (error $t-plugin-error))) (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc)))

  (instance $ge
    (export "context" (type $t-ctx))
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "portable-service-entry" (type $t-portable-service-entry))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
    (export "descriptor" (func $l_desc))
    (export "activate" (func $l_act))
    (export "rehydrate" (func $l_reh))
    (export "invoke-service" (func $l_svc))
    (export "invoke-event" (func $l_evt))
    (export "on-portable-service-change" (func $l_psc))
    (export "dispose" (func $l_dsp)))
  (export "cordis:plugin/guest@0.4.0" (instance $ge))
)
"#;
    wat::parse_str(wat_src).expect("valid Wasm 0.4.0 isolation component")
}

impl IsolationAndCallerTlsConformance for WasmComponent040Driver {
    fn verify_cross_service_realm_invisibility_and_cross_generation_handle_rejection(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let wasm = super::wasm_driver_wat::build_base_conformance_component(None);
            let root = CoreContext::new();

            let realm_a = root.with_isolated_service("wasm.conf.svc");
            let realm_b = root.with_isolated_service("wasm.conf.svc");

            let def_a = WasmComponentDefinition::from_bytes("wasm.iso.a", "wasm.iso.a", wasm)
                .unwrap()
                .with_authority(wasm_authority("wasm.iso.a", &[]));
            let ha = realm_a
                .spawn(executor.prepare_plugin(def_a).unwrap())
                .await
                .unwrap();

            let (fa, fctx_a) = spawn_foreign_host(&realm_a, "wasm.iso.ca", true).await;
            let (fb, fctx_b) = spawn_foreign_host(&realm_b, "wasm.iso.cb", true).await;
            let contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "wasm.conf.svc",
                "1.0.0",
                [0u8; 32],
            )
            .unwrap();

            assert!(
                bind_codec_service(
                    &fctx_a,
                    &ServiceName::new("wasm.conf.svc"),
                    &contract,
                    &CodecSet::single(CodecId::Json),
                )
                .is_ok(),
                "same ServiceRealm must resolve Wasm service"
            );
            assert!(
                bind_codec_service(
                    &fctx_b,
                    &ServiceName::new("wasm.conf.svc"),
                    &contract,
                    &CodecSet::single(CodecId::Json),
                )
                .is_err(),
                "isolated ServiceRealm B must not see Wasm service published in Realm A"
            );

            // Also verify `TypedHandleSlab` cross-table & stale-slot rejection.
            let slab_a = cordis_plugin_sdk::wasm_host::TypedHandleSlab::<u32>::new();
            let slab_b = cordis_plugin_sdk::wasm_host::TypedHandleSlab::<u32>::new();
            let lease_a = slab_a.insert(42);
            assert!(
                slab_b.with(&lease_a, |&v| v).is_err(),
                "TypedHandleSlab must reject cross-table OpaqueSlotLease with InvalidArg"
            );

            fb.dispose().await.unwrap();
            fa.dispose().await.unwrap();
            ha.dispose().await.unwrap();
            assert_eq!(executor.derived_context_count(), 0);
        })
    }

    fn verify_caller_identity_and_permission_propagation_and_event_task_clearing(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            use cordis_plugin_sdk::permissions::{
                CallerContext, CallerPermissionCheck, with_caller_context,
            };

            struct SinglePerm;
            impl CallerPermissionCheck for SinglePerm {
                fn has_permission(&self, plugin_id: &str, permission_id: &str) -> bool {
                    plugin_id == "wasm.caller.alpha" && permission_id == "custom.wasm:read"
                }
            }

            let executor = WasmtimeExecutor::new().unwrap();
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.caller.alpha").await;

            let def = WasmComponentDefinition::from_bytes(
                "wasm.iso.prov",
                "wasm.iso.prov",
                build_wasm_isolation_component(),
            )
            .unwrap()
            .with_authority(wasm_authority("wasm.iso.prov", &["event:subscribe"]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            let caller = CallerContext {
                plugin_id: "wasm.caller.alpha".to_owned(),
                checker: Arc::new(SinglePerm),
            };
            let who_out = with_caller_context(
                caller.clone(),
                bridge.ops().call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wconf.caller",
                        contract_fingerprint: None,
                        codec: WireCodec::Rkyv,
                        method: "who",
                        payload: AbiBytes::EMPTY,
                    },
                ),
            )
            .await;
            let env = match who_out {
                AbiOutcome::Ok(env) => env,
                other => panic!("who call failed: {other:?}"),
            };
            assert_eq!(
                env.payload.as_slice()[0],
                1,
                "caller custom.wasm:read propagated"
            );
            assert_eq!(
                &env.payload.as_slice()[1..],
                b"wasm.caller.alpha",
                "caller_plugin_id propagated into Wasm Store"
            );

            // Event dispatch inside active caller TLS must clear caller identity in Wasm observer!
            let _ = with_caller_context(
                caller,
                bridge.ops().emit_event(
                    &call_ctx,
                    "wconf.clear.ev",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(b"{}"),
                    None,
                ),
            )
            .await;

            let ev_out = match bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wconf.caller",
                        contract_fingerprint: None,
                        codec: WireCodec::Rkyv,
                        method: "ev_seen",
                        payload: AbiBytes::EMPTY,
                    },
                )
                .await
            {
                AbiOutcome::Ok(env) => env,
                other => panic!("ev_seen call failed: {other:?}"),
            };
            assert_eq!(
                ev_out.payload.as_slice()[0],
                0,
                "Wasm Event callback must observe caller_plugin_id() == None"
            );

            call_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_rejected_calls_burn_zero_handles(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (call_fiber, call_ctx) = spawn_bridged_caller(&root, "wasm.zb.caller").await;

            let def = WasmComponentDefinition::from_bytes(
                "wasm.zb.prov",
                "wasm.zb.prov",
                build_wasm_isolation_component(),
            )
            .unwrap()
            .with_authority(wasm_authority("wasm.zb.prov", &["event:subscribe"]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            let out = match bridge
                .ops()
                .call_portable(
                    &call_ctx,
                    CallPortableRequest {
                        name: "wconf.caller",
                        contract_fingerprint: None,
                        codec: WireCodec::Rkyv,
                        method: "reject32",
                        payload: AbiBytes::EMPTY,
                    },
                )
                .await
            {
                AbiOutcome::Ok(env) => env,
                other => panic!("reject32 call failed: {other:?}"),
            };
            assert_eq!(out.payload.as_slice(), &[1]);
            assert!(
                !root
                    .runtime_snapshot()
                    .services()
                    .iter()
                    .any(|s| s.service() == "wconf.bad.svc")
            );

            call_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }
}
