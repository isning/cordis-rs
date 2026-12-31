//! `EventListenerConformance` implementation for [`WasmComponent040Driver`].

use std::sync::Arc;

use cordis_core::Context as CoreContext;
use cordis_core::event::{OpaqueWirePayload, Routing, WireBytes};
use cordis_executor::{WasmComponentDefinition, WasmtimeExecutor, install_native_bridge};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::core_bridge::{CallPortableRequest, NativeBridgeService};
use cordis_plugin_abi::stabby_v1::AbiEnvelope;
use cordis_plugin_abi::v1::{AbiOutcome, AbiStatusCode, WireCodec};

use super::super::conformance_driver::{ConformanceFuture, EventListenerConformance};
use super::{WasmComponent040Driver, spawn_bridged_caller, spawn_foreign_host, wasm_authority};

/// Builds a `cordis:plugin@0.4.0` event listener & prefix subscription component:
/// - Subscribes:
///   - `cb_id = 1`: persistent `observer` on `"wconf.ev.notify"`
///   - `cb_id = 2`: `once` `observer` (`flags = 4`) on `"wconf.ev.notify"`
///   - `cb_id = 3`: `responder` (`role = 1`) on `"wconf.ev.query"`
///   - `cb_id = 4`: `mapper` (`role = 2`) on `"wconf.ev.map"`
///   - `cb_id = 5`: `subscribe-event-prefix` on `"audit."` skipping `origin-tag == Some(0x9999)`
/// - Publishes `"wconf.ev.ctl"` reporting `[persistent_hits, once_hits, prefix_hits, last_tag_low8]`,
///   and supporting `"over4m"` (calling `emit-event` with `> 4 MiB` payload and returning its status).
fn build_wasm_event_component() -> Vec<u8> {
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
    (export "scope" (type $h-scope (sub resource)))
    (export "context" (type $h-ctx (sub resource)))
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
    (export "[method]context.subscribe-event-prefix" (func
      (param "self" (borrow $h-ctx))
      (param "prefix" string)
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
  ))
  (alias export $host "context" (type $t-ctx))

  (core module $mem_mod
    (memory (export "memory") 80)
    (global $bump (mut i32) (i32.const 16384))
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
  (alias export $host "[method]context.subscribe-event" (func $f_sub))
  (alias export $host "[method]context.subscribe-event-prefix" (func $f_sub_pfx))
  (alias export $host "[method]context.emit-event" (func $f_emit))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_sub (canon lower (func $f_sub) (memory $mem) (realloc $realloc)))
  (core func $c_sub_pfx (canon lower (func $f_sub_pfx) (memory $mem) (realloc $realloc)))
  (core func $c_emit (canon lower (func $f_emit) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 80))
    (import "host" "provide" (func $host_provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "sub" (func $host_sub (param i32 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "sub-pfx" (func $host_sub_pfx (param i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "emit" (func $host_emit (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64 i32)))

    (global $root_ctx (mut i32) (i32.const 0))
    (global $persist_hits (mut i32) (i32.const 0))
    (global $once_hits (mut i32) (i32.const 0))
    (global $prefix_hits (mut i32) (i32.const 0))
    (global $last_tag (mut i32) (i32.const 0))

    (data (i32.const 0) "wasm-ev-guest")
    (data (i32.const 24) "Wasm Ev Guest")
    (data (i32.const 48) "0.4.0")
    (data (i32.const 64) "\00")
    (data (i32.const 80) "wconf.ev.ctl")
    (data (i32.const 104) "wconf.ev.notify")
    (data (i32.const 128) "wconf.ev.query")
    (data (i32.const 152) "wconf.ev.map")
    (data (i32.const 176) "audit.")
    (data (i32.const 192) "audit.huge")
    (data (i32.const 216) "\"answered\"")
    (data (i32.const 240) "\"mapped\"")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 13))
      (i32.store (i32.const 608) (i32.const 24))
      (i32.store (i32.const 612) (i32.const 13))
      (i32.store (i32.const 616) (i32.const 48))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 64))
      (i32.store (i32.const 628) (i32.const 1))
      (i32.const 600))

    (func $check_reg (param $ret i32) (result i32)
      (if (result i32) (i32.ne (i32.load8_u (local.get $ret)) (i32.const 0))
        (then
          (i32.store8 (i32.const 900) (i32.const 1))
          (i32.store8 (i32.const 904) (i32.load8_u (i32.add (local.get $ret) (i32.const 4))))
          (i32.store (i32.const 908) (i32.load (i32.add (local.get $ret) (i32.const 8))))
          (i32.store (i32.const 912) (i32.load (i32.add (local.get $ret) (i32.const 12))))
          (i32.store (i32.const 916) (i32.load (i32.add (local.get $ret) (i32.const 16))))
          (i32.store (i32.const 920) (i32.load (i32.add (local.get $ret) (i32.const 20))))
          (i32.const 1))
        (else (i32.const 0))))

    (func (export "activate") (param $ctx i32) (param i32 i32 i32) (result i32)
      (global.set $root_ctx (local.get $ctx))
      ;; global persistent observer (`flags = 1`)
      (call $host_sub (local.get $ctx) (i32.const 104) (i32.const 15) (i32.const 0) (i32.const 64) (i32.const 1) (i32.const 1) (i32.const 1) (i32.const 800))
      (if (call $check_reg (i32.const 800)) (then (return (i32.const 900))))
      ;; global + once observer (`flags = 1 | 4 = 5`)
      (call $host_sub (local.get $ctx) (i32.const 104) (i32.const 15) (i32.const 0) (i32.const 64) (i32.const 1) (i32.const 2) (i32.const 5) (i32.const 800))
      (if (call $check_reg (i32.const 800)) (then (return (i32.const 900))))
      ;; global responder (`role = 1`, `flags = 1`)
      (call $host_sub (local.get $ctx) (i32.const 128) (i32.const 14) (i32.const 1) (i32.const 64) (i32.const 1) (i32.const 3) (i32.const 1) (i32.const 800))
      (if (call $check_reg (i32.const 800)) (then (return (i32.const 900))))
      ;; global mapper (`role = 2`, `flags = 1`)
      (call $host_sub (local.get $ctx) (i32.const 152) (i32.const 12) (i32.const 2) (i32.const 64) (i32.const 1) (i32.const 4) (i32.const 1) (i32.const 800))
      (if (call $check_reg (i32.const 800)) (then (return (i32.const 900))))
      ;; global prefix subscriber (`flags = 1`)
      (call $host_sub_pfx (local.get $ctx) (i32.const 176) (i32.const 6) (i32.const 64) (i32.const 1) (i32.const 5) (i32.const 1) (i32.const 800))
      (if (call $check_reg (i32.const 800)) (then (return (i32.const 900))))
      ;; control service
      (call $host_provide (local.get $ctx) (i32.const 80) (i32.const 12) (i32.const 0) (i64.const 0) (i32.const 64) (i32.const 1) (i32.const 10) (i32.const 800))
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900))

    (func (export "rehydrate") (param i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 900) (i32.const 0)) (i32.const 900))

    (func (export "invoke-service") (param $cb i32) (param $codec i32) (param $m_ptr i32) (param $m_len i32) (param $p_ptr i32) (param $p_len i32) (result i32)
      (if (i32.eq (i32.load8_u (local.get $m_ptr)) (i32.const 111))
        (then
          ;; "over4m": emit > 4 MiB payload (4_194_305 bytes) from offset 65536
          (call $host_emit
            (global.get $root_ctx) (i32.const 192) (i32.const 10)
            (i32.const 0) (i32.const 0)
            (i32.const 0)
            (i32.const 65536) (i32.const 4194305)
            (i32.const 0) (i64.const 0)
            (i32.const 1200))
          (i32.store8 (i32.const 940) (i32.load8_u (i32.const 1200)))
          (i32.store8 (i32.const 941) (i32.load8_u (i32.const 1204)))
          (i32.store8 (i32.const 960) (i32.const 0))
          (i32.store8 (i32.const 964) (local.get $codec))
          (i32.store (i32.const 968) (local.get $m_ptr))
          (i32.store (i32.const 972) (local.get $m_len))
          (i32.store (i32.const 976) (i32.const 940))
          (i32.store (i32.const 980) (i32.const 2))
          (return (i32.const 960))
        )
      )
      (i32.store8 (i32.const 940) (global.get $persist_hits))
      (i32.store8 (i32.const 941) (global.get $once_hits))
      (i32.store8 (i32.const 942) (global.get $prefix_hits))
      (i32.store8 (i32.const 943) (global.get $last_tag))
      (i32.store8 (i32.const 960) (i32.const 0))
      (i32.store8 (i32.const 964) (local.get $codec))
      (i32.store (i32.const 968) (local.get $m_ptr))
      (i32.store (i32.const 972) (local.get $m_len))
      (i32.store (i32.const 976) (i32.const 940))
      (i32.store (i32.const 980) (i32.const 4))
      (i32.const 960))

    (func (export "invoke-event")
      (param $cb i32) (param $codec i32) (param $n_ptr i32) (param $n_len i32) (param $p_ptr i32) (param $p_len i32) (param $o_disc i32) (param $o_val i64)
      (result i32)
      (if (i32.eq (local.get $cb) (i32.const 1))
        (then (global.set $persist_hits (i32.add (global.get $persist_hits) (i32.const 1)))))
      (if (i32.eq (local.get $cb) (i32.const 2))
        (then (global.set $once_hits (i32.add (global.get $once_hits) (i32.const 1)))))
      (if (i32.eq (local.get $cb) (i32.const 3))
        (then
          ;; responder: if payload[1] == 'h' (104, `"hit"`), return Some(`"answered"`)
          (if (i32.eq (i32.load8_u (i32.add (local.get $p_ptr) (i32.const 1))) (i32.const 104))
            (then
              (i32.store8 (i32.const 1024) (i32.const 0))
              (i32.store8 (i32.const 1032) (i32.const 1))
              (i32.store8 (i32.const 1040) (local.get $codec))
              (i32.store (i32.const 1044) (local.get $n_ptr))
              (i32.store (i32.const 1048) (local.get $n_len))
              (i32.store (i32.const 1052) (i32.const 216))
              (i32.store (i32.const 1056) (i32.const 10))
              (i32.store8 (i32.const 1064) (i32.const 0))
              (i64.store (i32.const 1072) (i64.const 0))
              (return (i32.const 1024))
            )
          )
        )
      )
      (if (i32.eq (local.get $cb) (i32.const 4))
        (then
          ;; mapper: transform payload to `"mapped"`
          (i32.store8 (i32.const 1024) (i32.const 0))
          (i32.store8 (i32.const 1032) (i32.const 1))
          (i32.store8 (i32.const 1040) (local.get $codec))
          (i32.store (i32.const 1044) (local.get $n_ptr))
          (i32.store (i32.const 1048) (local.get $n_len))
          (i32.store (i32.const 1052) (i32.const 240))
          (i32.store (i32.const 1056) (i32.const 8))
          (i32.store8 (i32.const 1064) (i32.const 0))
          (i64.store (i32.const 1072) (i64.const 0))
          (return (i32.const 1024))
        )
      )
      (if (i32.eq (local.get $cb) (i32.const 5))
        (then
          ;; prefix observer: skip self origin_tag == Some(0x9999)
          (if (i32.or (i32.eq (local.get $o_disc) (i32.const 0)) (i64.ne (local.get $o_val) (i64.const 0x9999)))
            (then
              (global.set $prefix_hits (i32.add (global.get $prefix_hits) (i32.const 1)))
              (global.set $last_tag (i32.wrap_i64 (local.get $o_val)))
            )
          )
        )
      )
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
      (export "sub" (func $c_sub))
      (export "sub-pfx" (func $c_sub_pfx))
      (export "emit" (func $c_emit))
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
    wat::parse_str(wat_src).expect("valid Wasm 0.4.0 event conformance component")
}

impl EventListenerConformance for WasmComponent040Driver {
    fn verify_observer_responder_mapper_snapshot_and_once(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let limits = cordis_executor::WasmResourceLimits {
                max_memory_bytes: 8 * 1024 * 1024,
                ..Default::default()
            };
            let executor = WasmtimeExecutor::with_limits(limits).unwrap();
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (disp_fiber, disp_ctx) = spawn_bridged_caller(&root, "wasm.ev.disp").await;

            let def = WasmComponentDefinition::from_bytes(
                "wasm.ev.prov",
                "wasm.ev.prov",
                build_wasm_event_component(),
            )
            .unwrap()
            .with_authority(wasm_authority("wasm.ev.prov", &["event:subscribe"]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            for _ in 0..2 {
                let out = bridge
                    .ops()
                    .emit_event(
                        &disp_ctx,
                        "wconf.ev.notify",
                        Routing::Unscoped,
                        WireCodec::Json,
                        AbiBytes::from_slice(br#"{"n":1}"#),
                        None,
                    )
                    .await;
                assert!(matches!(out, AbiOutcome::Ok(())));
            }

            let stats = match bridge
                .ops()
                .call_portable(
                    &disp_ctx,
                    CallPortableRequest {
                        name: "wconf.ev.ctl",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "stats",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await
            {
                AbiOutcome::Ok(env) => env,
                other => panic!("stats call failed: {other:?}"),
            };
            assert_eq!(
                stats.payload.as_slice()[0],
                2,
                "persistent observer fires twice"
            );
            assert_eq!(stats.payload.as_slice()[1], 1, "once observer fires once");

            let hit = bridge
                .ops()
                .query_event(
                    &disp_ctx,
                    "wconf.ev.query",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""hit""#),
                    None,
                )
                .await;
            match hit {
                AbiOutcome::Ok(opt) => {
                    let env = Option::<AbiEnvelope>::from(opt).expect("responder hit");
                    assert_eq!(env.payload.as_slice(), br#""answered""#);
                }
                other => panic!("query hit failed: {other:?}"),
            }

            let miss = bridge
                .ops()
                .query_event(
                    &disp_ctx,
                    "wconf.ev.query",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""miss""#),
                    None,
                )
                .await;
            assert!(
                matches!(miss, AbiOutcome::Ok(opt) if Option::<AbiEnvelope>::from(opt).is_none())
            );

            let wf = bridge
                .ops()
                .waterfall_event(
                    &disp_ctx,
                    "wconf.ev.map",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(br#""seed""#),
                    None,
                )
                .await;
            match wf {
                AbiOutcome::Ok(env) => assert_eq!(env.payload.as_slice(), br#""mapped""#),
                other => panic!("mapper waterfall failed: {other:?}"),
            }

            disp_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_closed_generation_dispatch_and_stale_registration_removal(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let root = CoreContext::new();
            let (fiber, fctx) = spawn_foreign_host(&root, "wasm.ev.closed", true).await;
            let reg = fctx
                .on_wire_with(
                    "wasm.ev.stale",
                    cordis_core::event::WireCodecMask::from_bits(0x0F),
                    cordis_core::event::observer(|_, _: OpaqueWirePayload| async {
                        Ok::<(), std::convert::Infallible>(())
                    }),
                    cordis_core::event::ListenerOptions::default(),
                )
                .unwrap();

            fiber.dispose().await.unwrap();

            let err = fctx
                .emit_wire(
                    "wasm.ev.stale",
                    Routing::Unscoped,
                    OpaqueWirePayload {
                        codec: WireCodec::Json.into(),
                        bytes: WireBytes::Owned(Arc::new(b"{}".to_vec())),
                        origin_tag: None,
                    },
                )
                .await;
            assert!(err.is_err(), "closed generation emit_wire must fail closed");
            reg.remove();
        })
    }

    fn verify_origin_tag_loop_prevention_prefix_cap_and_subscribe_auth(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let limits = cordis_executor::WasmResourceLimits {
                max_memory_bytes: 8 * 1024 * 1024,
                ..Default::default()
            };
            let executor = WasmtimeExecutor::with_limits(limits).unwrap();
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (disp_fiber, disp_ctx) = spawn_bridged_caller(&root, "wasm.pfx.disp").await;

            // 1. Default restricted authority without `event:subscribe` rejects prefix subscription.
            let unauth_def = WasmComponentDefinition::from_bytes(
                "wasm.ev.unauth",
                "wasm.ev.unauth",
                build_wasm_event_component(),
            )
            .unwrap();
            let denied = root
                .spawn(executor.prepare_plugin(unauth_def).unwrap())
                .await
                .expect_err("restricted authority must reject event:subscribe");
            assert!(
                denied.to_string().contains("permission-denied")
                    || denied.to_string().contains("PermissionDenied"),
                "unexpected auth denial: {denied}"
            );

            // 2. Authorized Wasm component receives `origin_tag` and enforces `4 MiB` emit cap.
            let def = WasmComponentDefinition::from_bytes(
                "wasm.ev.prefix",
                "wasm.ev.prefix",
                build_wasm_event_component(),
            )
            .unwrap()
            .with_authority(wasm_authority("wasm.ev.prefix", &["event:subscribe"]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            let _ = bridge
                .ops()
                .emit_event(
                    &disp_ctx,
                    "audit.self",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(b"{}"),
                    Some(0x9999),
                )
                .await;
            let _ = bridge
                .ops()
                .emit_event(
                    &disp_ctx,
                    "audit.peer",
                    Routing::Unscoped,
                    WireCodec::Json,
                    AbiBytes::from_slice(b"{}"),
                    Some(0x1234),
                )
                .await;

            let stats = match bridge
                .ops()
                .call_portable(
                    &disp_ctx,
                    CallPortableRequest {
                        name: "wconf.ev.ctl",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "stats",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await
            {
                AbiOutcome::Ok(env) => env,
                other => panic!("stats failed: {other:?}"),
            };
            assert_eq!(
                stats.payload.as_slice()[2],
                1,
                "only non-self origin_tag recorded"
            );
            assert_eq!(
                stats.payload.as_slice()[3],
                0x34,
                "origin_tag 0x1234 forwarded intact"
            );

            let over4m = match bridge
                .ops()
                .call_portable(
                    &disp_ctx,
                    CallPortableRequest {
                        name: "wconf.ev.ctl",
                        contract_fingerprint: None,
                        codec: WireCodec::Json,
                        method: "over4m",
                        payload: AbiBytes::from_slice(b"{}"),
                    },
                )
                .await
            {
                AbiOutcome::Ok(env) => env,
                other => panic!("over4m probe failed: {other:?}"),
            };
            assert_eq!(
                over4m.payload.as_slice()[0],
                1,
                "emit > 4 MiB must return Err"
            );
            assert_eq!(
                over4m.payload.as_slice()[1],
                AbiStatusCode::QuotaExceeded as u8,
                "emit > 4 MiB must return QuotaExceeded"
            );

            disp_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }
}
