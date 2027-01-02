//! `WasmAllocationMode::Pooling` executing 100 consecutive
//! `activate -> hibernate -> rehydrate` cycles with zero slot leaks.

use crate::harness;
use std::time::Duration;

use cordis_backend_native::install_native_bridge;
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::Context as CoreContext;
use cordis_core::service::ServiceName;
use cordis_foreign::{
    CodecId, CodecSet, WasmAllocationMode, WasmResourceLimits, bind_codec_service,
};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::CodecMask;

use super::{
    ClosurePlugin, capture_foreign_context, default_portable_contract, provide_dynamic_portable,
    standard_test_authority,
};

fn build_hibernatable_component() -> Vec<u8> {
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
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.4.0" (instance $host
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
    (import "host" "provide-service" (func $provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "call-service" (func $call (param i32 i32 i32 i32 i64 i32 i32 i32 i32 i32 i32)))
    (import "host" "with-service-realms" (func $with-realms (param i32 i32 i32 i32)))

    (global $rehydrated (mut i32) (i32.const 0))
    (global $activate_call_ok (mut i32) (i32.const 0))

    (data (i32.const 100) "item5.pool")
    (data (i32.const 120) "0.4.0")
    (data (i32.const 140) "\00")
    (data (i32.const 160) "pool.echo")
    (data (i32.const 200) "pool.host")
    (data (i32.const 220) "ping")
    (data (i32.const 240) "{}")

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
      (i32.store (i32.const 1080) (i32.const 0))
      (i32.store (i32.const 1084) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "activate") (param $ctx i32) (param i32) (param i32) (param i32) (result i32)
      (local $ctx1 i32)
      (call $provide (local.get $ctx) (i32.const 160) (i32.const 9) (i32.const 0) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 1) (i32.const 2048))
      (call $with-realms (local.get $ctx) (i32.const 2104) (i32.const 0) (i32.const 2048))
      (local.set $ctx1 (i32.load (i32.const 2052)))
      (call $call (local.get $ctx1) (i32.const 200) (i32.const 9) (i32.const 0) (i64.const 0) (i32.const 0) (i32.const 220) (i32.const 4) (i32.const 240) (i32.const 2) (i32.const 2200))
      (if (i32.eq (i32.load8_u (i32.const 2200)) (i32.const 0))
        (then (global.set $activate_call_ok (i32.const 1)))
      )
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
    )

    (func (export "rehydrate") (param $ctx i32) (param i32) (param i32) (param i32) (result i32)
      (global.set $rehydrated (i32.const 1))
      (call $provide (local.get $ctx) (i32.const 160) (i32.const 9) (i32.const 0) (i64.const 0) (i32.const 140) (i32.const 1) (i32.const 1) (i32.const 2048))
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

    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 2800) (i32.const 0))
      (i32.store8 (i32.const 2808) (i32.const 0))
      (i32.const 2800)
    )

    (func (export "on-portable-service-change") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 2400) (i32.const 0))
      (i32.const 2400)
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
    wat::parse_str(wat_src).expect("parse pooling hibernation WAT")
}

crate::harness::cordis_test!(
    async fn wasm_pooling_100_hibernate_rehydrate_cycles_zero_slot_leaks() {
        let limits = WasmResourceLimits {
            allocation_mode: WasmAllocationMode::Pooling {
                max_concurrent_instances: 4,
                max_memories: 4,
                max_tables: 4,
            },
            ..WasmResourceLimits::default()
        };
        let executor =
            WasmtimeExecutor::with_limits(limits).expect("create pooled WasmtimeExecutor");
        let root = CoreContext::new();
        let _native_bridge = install_native_bridge(&root).expect("install native bridge");

        let host_provider = root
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
            .expect("spawn host provider");

        let bytes = build_hibernatable_component();
        let def = WasmComponentDefinition::from_bytes("item5.pool", "item5.pool", bytes)
            .expect("valid pooling def")
            .with_authority(standard_test_authority("item5.pool", &[]))
            .with_hibernatable(true);

        let handle = root
            .spawn(executor.prepare_plugin(def).expect("prepare pooling"))
            .await
            .expect("spawn pooling");

        let (bridge_fiber, fctx) = capture_foreign_context(&root).await;
        let svc = bind_codec_service(
            &fctx,
            &ServiceName::new("pool.echo"),
            &default_portable_contract("pool.echo"),
            &CodecSet::new([CodecId::Json]),
        )
        .expect("bind pool.echo");

        assert_eq!(svc.call("ping", b"{}".to_vec()).await.unwrap(), vec![0, 1]);
        assert_eq!(executor.derived_context_count(), 1);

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

        bridge_fiber.dispose().await.expect("dispose bridge fiber");
        handle.dispose().await.expect("dispose pooling");
        host_provider
            .dispose()
            .await
            .expect("dispose host provider");
        assert_eq!(executor.live_store_count(), 0);
        assert_eq!(executor.hibernated_plugin_count(), 0);
        assert_eq!(executor.derived_context_count(), 0);
    }
);
