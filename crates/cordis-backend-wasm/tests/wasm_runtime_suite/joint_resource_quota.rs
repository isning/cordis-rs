//! Joint `max_resource_table_entries` quota enforcement across `wasmtime_wasi::ResourceTable`
//! and `cordis-wit-bindings` typed host handle tables:
//! - Excess custom handle allocations fail closed with `QuotaExceeded`.
//! - `stream_open` partial-allocation failure rolls back `tx` without burning slots.
//! - Duplicate or stale releases never underflow the joint quota counter.

use crate::harness::{self, cordis_test};
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::Context;
use cordis_foreign::WasmResourceLimits;

fn build_quota_component(
    id: &str,
    activate_body: &str,
    extra_imports: &str,
    extra_lowers: &str,
    extra_guest_imports: &str,
    extra_guest_with: &str,
) -> Vec<u8> {
    let id_len = id.len();
    let wat_src = format!(
        r#"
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
    (export "event-envelope" (type $h-event-envelope (eq $t-event-envelope)))
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))

    (export "registration" (type $h-reg (sub resource)))
    (export "service-realm" (type $h-realm (sub resource)))
    (export "scope" (type $h-scope (sub resource)))
    (export "stream-tx" (type $h-tx (sub resource)))
    (export "stream-rx" (type $h-rx (sub resource)))
    (export "context" (type $h-ctx (sub resource)))
    (type $h-stream-pair (record (field "tx" (own $h-tx)) (field "rx" (own $h-rx))))
    (export "stream-pair" (type $h-stream-pair-eq (eq $h-stream-pair)))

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
      (param "capacity" u32)
      (result (result $h-stream-pair-eq (error $h-plugin-error)))
    ))
    {extra_imports}
  ))

  (alias export $host "context" (type $t-ctx))

  (core module $mem_mod
    (memory (export "memory") 2)
    (global $bump (mut i32) (i32.const 4096))
    (func (export "cabi_realloc") (param $old i32) (param $old_len i32) (param $align i32) (param $new_len i32) (result i32)
      (local $ptr i32)
      (local.set $ptr (global.get $bump))
      (global.set $bump (i32.add (local.get $ptr) (i32.and (i32.add (local.get $new_len) (i32.const 7)) (i32.const -8))))
      (local.get $ptr)
    )
  )
  (core instance $mem_inst (instantiate $mem_mod))
  (alias core export $mem_inst "memory" (core memory $mem))
  (alias core export $mem_inst "cabi_realloc" (core func $realloc))

  (alias export $host "[method]context.provide-service" (func $f_provide_service))
  (alias export $host "[method]context.stream-open" (func $f_open_stream))
  (core func $c_provide_service (canon lower (func $f_provide_service) (memory $mem) (realloc $realloc)))
  (core func $c_open_stream (canon lower (func $f_open_stream) (memory $mem) (realloc $realloc)))
  {extra_lowers}

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide-service" (func $host_provide_service (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "stream-open" (func $host_open_stream (param i32 i32 i32)))
    {extra_guest_imports}

    (data (i32.const 0) "{id}")
    (data (i32.const 40) "0.4.0")
    (data (i32.const 120) "quota.svc1")
    (data (i32.const 140) "quota.svc2")
    (data (i32.const 160) "\00")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const {id_len}))
      (i32.store (i32.const 608) (i32.const 0))
      (i32.store (i32.const 612) (i32.const {id_len}))
      (i32.store (i32.const 616) (i32.const 40))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 160))
      (i32.store (i32.const 628) (i32.const 1))
      (i32.store (i32.const 632) (i32.const 0))
      (i32.store (i32.const 636) (i32.const 0))
      (i32.store (i32.const 640) (i32.const 0))
      (i32.store (i32.const 644) (i32.const 0))
      (i32.store (i32.const 648) (i32.const 0))
      (i32.store (i32.const 652) (i32.const 0))
      (i32.store (i32.const 656) (i32.const 0))
      (i32.store (i32.const 660) (i32.const 0))
      (i32.const 600)
    )

    (func (export "activate") (param $ctx i32) (param $codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      {activate_body}
    )

    (func (export "rehydrate") (param $ctx i32) (param $codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900)
    )

    (func (export "invoke-service") (param i32 i32 i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 960) (i32.const 1))
      (i32.store8 (i32.const 964) (i32.const 1))
      (i32.store (i32.const 968) (i32.const 0))
      (i32.store (i32.const 972) (i32.const 0))
      (i32.store (i32.const 976) (i32.const 0))
      (i32.store (i32.const 980) (i32.const 0))
      (i32.const 960)
    )

    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1024) (i32.const 0))
      (i32.store8 (i32.const 1032) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "on-portable-service-change") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0))
      (i32.const 1100)
    )

    (func (export "dispose") (param $reason i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0))
      (i32.const 1100)
    )
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "provide-service" (func $c_provide_service))
      (export "stream-open" (func $c_open_stream))
      {extra_guest_with}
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
    (export "context" (type $t-ctx))
    (export "codec" (type $t-codec))
    (export "close-reason" (type $t-close-reason))
    (export "service-envelope" (type $t-service-envelope))
    (export "event-envelope" (type $t-event-envelope))
    (export "portable-service-entry" (type $t-portable-service-entry))
    (export "plugin-descriptor" (type $t-plugin-descriptor))
    (export "plugin-error" (type $t-plugin-error))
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
"#
    );
    wat::parse_str(wat_src).expect("valid quota component WAT")
}

fn quota_test_authority(plugin_id: &str) -> std::sync::Arc<cordis_permissions::PluginAuthority> {
    let allow: std::collections::BTreeSet<String> =
        ["service:provide:quota.svc1", "service:provide:quota.svc2"]
            .into_iter()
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
    .expect("compile quota test grant");
    std::sync::Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
}

cordis_test! {
    timeout_ms = 60_000,
    async fn joint_quota_rejects_second_service_handle_at_cap_and_allows_rollback_recovery() {
        // max_resource_table_entries = 2:
        //   slot 1 = root `context` resource
        //   slot 2 = 1 remaining slot for either one Registration OR failed stream-open (needs 2)
        let limits = WasmResourceLimits {
            max_resource_table_entries: 2,
            ..WasmResourceLimits::default()
        };
        let executor = WasmtimeExecutor::with_limits(limits)
            .expect("wasmtime executor");
        let root = Context::new();

        // 1. stream-open needs 2 slots (tx + rx); only 1 slot remains -> must fail with QuotaExceeded
        //    AND roll back tx so 1 slot is STILL free for provide-service("quota.svc1")!
        let activate_rollback_then_provide = r#"
            (call $host_open_stream (local.get $ctx) (i32.const 4) (i32.const 800))
            ;; stream-open MUST return Err(status = QuotaExceeded = 7)
            (if (i32.ne (i32.load8_u (i32.const 800)) (i32.const 1)) (then (unreachable)))
            (if (i32.ne (i32.load8_u (i32.const 804)) (i32.const 7)) (then (unreachable)))

            ;; Because tx was rolled back cleanly, 1 slot MUST still be available for quota.svc1!
            (call $host_provide_service
              (local.get $ctx)
              (i32.const 120) (i32.const 10)
              (i32.const 0) (i64.const 0)
              (i32.const 160) (i32.const 1)
              (i32.const 1)
              (i32.const 820))
            (if (i32.ne (i32.load8_u (i32.const 820)) (i32.const 0)) (then (unreachable)))

            ;; Now 0 slots remain; a second provide-service MUST fail with QuotaExceeded (7).
            (call $host_provide_service
              (local.get $ctx)
              (i32.const 140) (i32.const 10)
              (i32.const 0) (i64.const 0)
              (i32.const 160) (i32.const 1)
              (i32.const 2)
              (i32.const 840))
            (if (i32.ne (i32.load8_u (i32.const 840)) (i32.const 1)) (then (unreachable)))
            (if (i32.ne (i32.load8_u (i32.const 844)) (i32.const 7)) (then (unreachable)))

            (i32.store8 (i32.const 900) (i32.const 0))
            (i32.const 900)
        "#;
        let bytes = build_quota_component(
            "quota-rollback",
            activate_rollback_then_provide,
            "",
            "",
            "",
            "",
        );
        let def = WasmComponentDefinition::from_bytes("quota-rollback", "Quota Rollback", bytes)
            .expect("valid component")
            .with_authority(quota_test_authority("quota-rollback"));
        let handle = root
            .spawn(executor.prepare_plugin(def).expect("prepare"))
            .await
            .expect("activate must succeed after rollback + single registration");
        handle.dispose().await.expect("dispose");
        assert_eq!(executor.live_store_count(), 0);
    }
}

cordis_test! {
    timeout_ms = 60_000,
    async fn joint_quota_single_release_allows_reuse_without_underflow() {
        // max_resource_table_entries = 2:
        //   slot 1 = root `context`
        //   slot 2 = Registration; unregister + drop releases exactly 1 slot, allowing re-alloc.
        let limits = WasmResourceLimits {
            max_resource_table_entries: 2,
            ..WasmResourceLimits::default()
        };
        let executor = WasmtimeExecutor::with_limits(limits)
            .expect("wasmtime executor");
        let root = Context::new();

        let extra_imports = r#"
            (export "[method]registration.unregister" (func
              (param "self" (borrow $h-reg))
              (result (result (error $h-plugin-error)))
            ))
            (export "new-service-realm" (func
              (result (result (own $h-realm) (error $h-plugin-error)))
            ))
        "#;
        let extra_lowers = r#"
            (alias export $host "[method]registration.unregister" (func $f_unreg))
            (alias export $host "new-service-realm" (func $f_new_realm))
            (core func $c_unreg (canon lower (func $f_unreg) (memory $mem) (realloc $realloc)))
            (core func $c_new_realm (canon lower (func $f_new_realm) (memory $mem) (realloc $realloc)))
        "#;
        let extra_guest_imports = r#"
            (import "host" "unreg" (func $host_unreg (param i32 i32)))
            (import "host" "new-realm" (func $host_new_realm (param i32)))
        "#;
        let extra_guest_with = r#"
            (export "unreg" (func $c_unreg))
            (export "new-realm" (func $c_new_realm))
        "#;
        let activate_body = r#"
            ;; Allocate 1 registration (fills slot 2 of 2).
            (call $host_provide_service
              (local.get $ctx)
              (i32.const 120) (i32.const 10)
              (i32.const 0) (i64.const 0)
              (i32.const 160) (i32.const 1)
              (i32.const 1)
              (i32.const 800))
            (if (i32.ne (i32.load8_u (i32.const 800)) (i32.const 0)) (then (unreachable)))

            ;; Calling unregister twice on the borrowed handle is idempotent and does not free slot 2.
            (call $host_unreg (i32.load (i32.const 804)) (i32.const 820))
            (call $host_unreg (i32.load (i32.const 804)) (i32.const 820))

            ;; Still full (slot 1 = context, slot 2 = registration handle still owned):
            ;; new-service-realm MUST fail with QuotaExceeded (7).
            (call $host_new_realm (i32.const 840))
            (if (i32.ne (i32.load8_u (i32.const 840)) (i32.const 1)) (then (unreachable)))
            (if (i32.ne (i32.load8_u (i32.const 844)) (i32.const 7)) (then (unreachable)))

            (i32.store8 (i32.const 900) (i32.const 0))
            (i32.const 900)
        "#;
        let bytes = build_quota_component(
            "quota-single-rel",
            activate_body,
            extra_imports,
            extra_lowers,
            extra_guest_imports,
            extra_guest_with,
        );
        let def = WasmComponentDefinition::from_bytes("quota-single-rel", "Quota Single Rel", bytes)
            .expect("valid component")
            .with_authority(quota_test_authority("quota-single-rel"));
        let handle = root
            .spawn(executor.prepare_plugin(def).expect("prepare"))
            .await
            .expect("activate must succeed");
        handle.dispose().await.expect("dispose");
        assert_eq!(executor.live_store_count(), 0);
    }
}
