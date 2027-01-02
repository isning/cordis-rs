pub(super) fn build_raw_wit_component(
    require_net_cap: bool,
    trap_in_activate: bool,
    trap_in_service: bool,
) -> Vec<u8> {
    let (perms_disc, perms_len) = if require_net_cap { (1, 51) } else { (0, 0) };
    let activate_body = if trap_in_activate {
        "unreachable"
    } else {
        r#"
        ;; 1. Call context.generation(ctx)
        (drop (call $host_generation (local.get $ctx)))

        ;; 2. Call context.provide_service(ctx, "wasm.echo", fingerprint=None, [CBOR=1, JSON=0], callback_id=1)
        (call $host_provide_service
          (local.get $ctx)
          (i32.const 120) (i32.const 9)
          (i32.const 0) (i64.const 0)
          (i32.const 160) (i32.const 2)
          (i32.const 1)
          (i32.const 800))

        ;; 3. Call context.subscribe_event(ctx, "wasm.ping", responder=1, [JSON=0], callback_id=2, flags=global(1))
        (call $host_subscribe_event
          (local.get $ctx)
          (i32.const 180) (i32.const 9)
          (i32.const 1)
          (i32.const 161) (i32.const 1)
          (i32.const 2)
          (i32.const 1)
          (i32.const 832))

        ;; 3b. Call context.subscribe_event(ctx, "wasm.map", mapper=2, [JSON=0], callback_id=3, flags=global(1))
        (call $host_subscribe_event
          (local.get $ctx)
          (i32.const 280) (i32.const 8)
          (i32.const 2)
          (i32.const 161) (i32.const 1)
          (i32.const 3)
          (i32.const 1)
          (i32.const 920))

        ;; 4. Call context.emit_event(ctx, "wasm.started", target_scope=None, JSON=0, "{\"started\":true}", origin=None)
        (call $host_emit_event
          (local.get $ctx)
          (i32.const 200) (i32.const 12)
          (i32.const 0) (i32.const 0)
          (i32.const 0)
          (i32.const 220) (i32.const 16)
          (i32.const 0)
          (i64.const 0)
          (i32.const 864))

        ;; Return Ok(()) at retptr 900
        (i32.store8 (i32.const 900) (i32.const 0))
        (i32.const 900)
        "#
    };

    let invoke_service_body = if trap_in_service {
        "unreachable"
    } else {
        r#"
        ;; Echo back the exact codec, method, and payload in Ok(service-envelope) at retptr 960
        (i32.store8 (i32.const 960) (i32.const 0))
        (i32.store8 (i32.const 964) (local.get $codec))
        (i32.store (i32.const 968) (local.get $method_ptr))
        (i32.store (i32.const 972) (local.get $method_len))
        (i32.store (i32.const 976) (local.get $payload_ptr))
        (i32.store (i32.const 980) (local.get $payload_len))
        (i32.const 960)
        "#
    };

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
    (export "scope" (type $h-scope (sub resource)))
    (export "context" (type $h-ctx (sub resource)))

    (export "[method]context.generation" (func (param "self" (borrow $h-ctx)) (result u64)))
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

  (alias export $host "[method]context.generation" (func $f_generation))
  (alias export $host "[method]context.provide-service" (func $f_provide_service))
  (alias export $host "[method]context.subscribe-event" (func $f_subscribe_event))
  (alias export $host "[method]context.emit-event" (func $f_emit_event))

  (core func $c_generation (canon lower (func $f_generation)))
  (core func $c_provide_service (canon lower (func $f_provide_service) (memory $mem) (realloc $realloc)))
  (core func $c_subscribe_event (canon lower (func $f_subscribe_event) (memory $mem) (realloc $realloc)))
  (core func $c_emit_event (canon lower (func $f_emit_event) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "generation" (func $host_generation (param i32) (result i64)))
    (import "host" "provide-service" (func $host_provide_service (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "subscribe-event" (func $host_subscribe_event (param i32 i32 i32 i32 i32 i32 i32 i32 i32)))
    (import "host" "emit-event" (func $host_emit_event (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64 i32)))

    (data (i32.const 0) "raw-wit-plugin")
    (data (i32.const 20) "Raw WIT Plugin")
    (data (i32.const 40) "0.4.0")
    (data (i32.const 50) "[{{\"name\":\"net:http\",\"scope\":\"https://example.com\"}}]")
    (data (i32.const 120) "wasm.echo")
    (data (i32.const 160) "\01\00")
    (data (i32.const 180) "wasm.ping")
    (data (i32.const 200) "wasm.started")
    (data (i32.const 220) "{{\"started\":true}}")
    (data (i32.const 260) "{{\"pong\":\"wasm\"}}")
    (data (i32.const 280) "wasm.map")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 14))
      (i32.store (i32.const 608) (i32.const 20))
      (i32.store (i32.const 612) (i32.const 14))
      (i32.store (i32.const 616) (i32.const 40))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 160))
      (i32.store (i32.const 628) (i32.const 2))
      (i32.store (i32.const 632) (i32.const 0))
      (i32.store (i32.const 636) (i32.const 0))
      (i32.store (i32.const 640) (i32.const {perms_disc}))
      (i32.store (i32.const 644) (i32.const 50))
      (i32.store (i32.const 648) (i32.const {perms_len}))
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

    (func (export "invoke-service")
      (param $cb_id i32)
      (param $codec i32)
      (param $method_ptr i32)
      (param $method_len i32)
      (param $payload_ptr i32)
      (param $payload_len i32)
      (result i32)
      {invoke_service_body}
    )

    (func (export "invoke-event")
      (param $cb_id i32)
      (param $codec i32)
      (param $name_ptr i32)
      (param $name_len i32)
      (param $payload_ptr i32)
      (param $payload_len i32)
      (param $origin_disc i32)
      (param $origin_val i64)
      (result i32)
      ;; Return Ok(Some(EventEnvelope)) at 8-byte aligned 1024
      (i32.store8 (i32.const 1024) (i32.const 0))
      (i32.store8 (i32.const 1032) (i32.const 1))
      (i32.store8 (i32.const 1040) (i32.const 0))
      (i32.store (i32.const 1044) (i32.const 180))
      (i32.store (i32.const 1048) (i32.const 9))
      (i32.store (i32.const 1052) (i32.const 260))
      (i32.store (i32.const 1056) (i32.const 15))
      (i32.store8 (i32.const 1064) (local.get $origin_disc))
      (i64.store (i32.const 1072) (local.get $origin_val))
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
      (export "generation" (func $c_generation))
      (export "provide-service" (func $c_provide_service))
      (export "subscribe-event" (func $c_subscribe_event))
      (export "emit-event" (func $c_emit_event))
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

    wat::parse_str(&wat_src).expect("raw WIT Wasm Component WAT must parse")
}
