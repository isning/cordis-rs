//! Wasm Component context-handle routing (`new-service-realm`,
//! `with-service-realms`, `with-child-scope`, `registration.unregister`,
//! `canon resource.drop`, and zero leaked derived contexts).

use crate::harness;
use std::sync::Arc;

use cordis_backend_native::install_native_bridge;
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::Context as CoreContext;
use cordis_core::service::ServiceName;
use cordis_foreign::{CodecId, CodecSet, bind_codec_service};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::{CodecMask, WireCodec};
use parking_lot::Mutex;

use super::{
    ClosurePlugin, capture_foreign_context, default_portable_contract, emit_wire_tagged,
    on_wire_prefix_tagged, provide_dynamic_portable, standard_test_authority,
};

fn build_context_routing_component() -> Vec<u8> {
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
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))

    (export "registration" (type $h-reg (sub resource)))
    (export "service-realm" (type $h-realm (sub resource)))
    (export "scope" (type $h-scope (sub resource)))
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
      (param "contract-fingerprint" (option u64))
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
    (export "[method]context.call-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" (option u64))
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
      (param "target-scope" (option (borrow $h-scope)))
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
    (import "host" "provide-service" (func $provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "unregister" (func $unregister (param i32 i32)))
    (import "host" "call-service" (func $call (param i32 i32 i32 i32 i64 i32 i32 i32 i32 i32 i32)))
    (import "host" "subscribe-event" (func $subscribe (param i32 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "emit-event" (func $emit (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64 i32)))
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

    (data (i32.const 100) "item1.ctx")
    (data (i32.const 120) "0.4.0")
    (data (i32.const 140) "\00")
    (data (i32.const 160) "realm.echo")
    (data (i32.const 180) "probe.verify")
    (data (i32.const 200) "scope/ping")
    (data (i32.const 220) "ping")
    (data (i32.const 240) "from-realm-a")
    (data (i32.const 280) "{}")
    (data (i32.const 320) "item1.ephemeral")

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
      (i32.store (i32.const 1064) (i32.const 0))
      (i32.store (i32.const 1068) (i32.const 0))
      (i32.store (i32.const 1072) (i32.const 0))
      (i32.store (i32.const 1076) (i32.const 0))
      (i32.store (i32.const 1080) (i32.const 0))
      (i32.store (i32.const 1084) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "activate") (param $ctx i32) (param $cfg_codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (local $realm_a i32)
      (local $realm_b i32)

      (call $new-realm (i32.const 2048))
      (local.set $realm_a (i32.load (i32.const 2052)))
      (call $new-realm (i32.const 2048))
      (local.set $realm_b (i32.load (i32.const 2052)))

      (i32.store (i32.const 2104) (i32.const 160))
      (i32.store (i32.const 2108) (i32.const 10))
      (i32.store (i32.const 2112) (local.get $realm_a))
      (call $with-realms (local.get $ctx) (i32.const 2104) (i32.const 1) (i32.const 2048))
      (global.set $ctx_a (i32.load (i32.const 2052)))

      (i32.store (i32.const 2104) (i32.const 160))
      (i32.store (i32.const 2108) (i32.const 10))
      (i32.store (i32.const 2112) (local.get $realm_b))
      (call $with-realms (local.get $ctx) (i32.const 2104) (i32.const 1) (i32.const 2048))
      (global.set $ctx_b (i32.load (i32.const 2052)))

      (call $drop-realm (local.get $realm_a))
      (call $drop-realm (local.get $realm_b))

      (call $call (local.get $ctx) (i32.const 160) (i32.const 10) (i32.const 0) (i64.const 0) (i32.const 0) (i32.const 220) (i32.const 4) (i32.const 280) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 0))
        (then (global.set $a_ok (i32.const 1)))
      )

      (call $call (global.get $ctx_a) (i32.const 160) (i32.const 10) (i32.const 0) (i64.const 0) (i32.const 0) (i32.const 220) (i32.const 4) (i32.const 280) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 1))
        (then (global.set $b_ok (i32.const 1)))
      )

      (call $with-child (local.get $ctx) (i32.const 2048))
      (global.set $child_1 (i32.load (i32.const 2052)))
      (call $with-child (local.get $ctx) (i32.const 2048))
      (global.set $child_2 (i32.load (i32.const 2052)))

      (call $emit (global.get $child_1) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 280) (i32.const 2) (i32.const 1) (i64.const 777) (i32.const 2048))

      (call $subscribe (global.get $child_1) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 140) (i32.const 1) (i32.const 10) (i32.const 0) (i32.const 2048))
      (call $subscribe (global.get $child_2) (i32.const 200) (i32.const 10) (i32.const 0) (i32.const 140) (i32.const 1) (i32.const 20) (i32.const 0) (i32.const 2048))

      (call $provide (local.get $ctx) (i32.const 180) (i32.const 12) (i32.const 0) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 3) (i32.const 2048))
      (call $provide (local.get $ctx) (i32.const 320) (i32.const 15) (i32.const 0) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 4) (i32.const 2048))
      (global.set $ephemeral_reg (i32.load (i32.const 2052)))

      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "rehydrate") (param i32 i32 i32 i32) (result i32)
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

    (func (export "invoke-event") (param $cb_id i32) (param $codec i32) (param $nptr i32) (param $nlen i32) (param $pptr i32) (param $plen i32) (param $odisc i32) (param $oval i64) (result i32)
      (if (i32.eq (local.get $cb_id) (i32.const 10))
        (then (global.set $child1_hits (i32.add (global.get $child1_hits) (i32.const 1))))
      )
      (if (i32.eq (local.get $cb_id) (i32.const 20))
        (then (global.set $child2_hits (i32.add (global.get $child2_hits) (i32.const 1))))
      )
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
    wat::parse_str(wat_src).expect("parse context routing WAT component")
}

crate::harness::cordis_test!(
    async fn wasm_context_handle_realms_child_scope_and_zero_leaks() {
        let executor = WasmtimeExecutor::new().expect("create executor");
        let root = CoreContext::new();
        let _native_bridge = install_native_bridge(&root).expect("install native bridge");

        let seen_origin = Arc::new(Mutex::new(None::<Option<u64>>));
        let host_provider = root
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

        let bytes = build_context_routing_component();
        let def = WasmComponentDefinition::from_bytes("item1.ctx", "item1.ctx", bytes)
            .expect("valid component")
            .with_authority(standard_test_authority("item1.ctx", &[]));

        let handle = root
            .spawn(executor.prepare_plugin(def).expect("prepare component"))
            .await
            .expect("spawn component");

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

        emit_wire_tagged(&root, "scope/ping", WireCodec::Json, b"{}".to_vec(), None).await;

        let (bridge_fiber, fctx) = capture_foreign_context(&root).await;
        let probe = bind_codec_service(
            &fctx,
            &ServiceName::new("probe.verify"),
            &default_portable_contract("probe.verify"),
            &CodecSet::new([CodecId::Json]),
        )
        .expect("bind probe.verify");

        let summary = probe.call("check", b"{}".to_vec()).await.expect("check");
        assert_eq!(
            summary,
            vec![1, 1, 1, 1],
            "expected root_ok=1, isolated_ctx_a_denied=1, child1_hits=1, child2_hits=1"
        );

        let ephemeral_contract = default_portable_contract("item1.ephemeral");
        let ephemeral = bind_codec_service(
            &fctx,
            &ServiceName::new("item1.ephemeral"),
            &ephemeral_contract,
            &CodecSet::new([CodecId::Json]),
        )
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
            .is_err(),
            "registration.unregister must withdraw item1.ephemeral from the service registry"
        );

        let _ = probe
            .call("drop_derived", b"{}".to_vec())
            .await
            .expect("drop_derived");
        assert_eq!(
            executor.derived_context_count(),
            0,
            "derived_context_count must drop to 0 after explicit resource.drop"
        );

        bridge_fiber.dispose().await.expect("dispose bridge fiber");
        handle.dispose().await.expect("dispose component");
        host_provider
            .dispose()
            .await
            .expect("dispose host provider");
        assert_eq!(executor.derived_context_count(), 0);
        assert_eq!(executor.live_store_count(), 0);
    }
);
