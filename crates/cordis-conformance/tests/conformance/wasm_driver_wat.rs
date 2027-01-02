//! WIT `cordis:plugin@0.4.0` base component fixture builder for [`WasmComponent040Driver`].

/// - `config = b""` or `config[0] == 0`: publishes `"wasm.conf.svc"` with all 4 codecs
///   (`[json, cbor, rkyv, postcard]`) and `fingerprint`.
///   - `method == "echo"`: echoes `(codec, payload)` verbatim (4-codec roundtrip).
///   - `method == "status"`: `payload[0]` is `raw_u32` (`0..=14`), `payload[1..]` is `code`;
///     returns `ok("\"ok\"")` when `0`, else `err(plugin-error { status, code, message })`.
///   - `method == "depth"`: validates JSON bracket nesting depth `<= 64`, returning
///     `invalid-arg` (`1`) when depth `> 64`.
///   - `method == "trap"`: executes Wasm `unreachable`.
///   - `method == "bigerr"`: returns `internal` (`9`) with a `70_000`-byte message.
/// - `config[0] == 2`: emits `"wasm.conf.ev"` and logs `"wasm-040-log-canary"`.
/// - `config[0] == 3`: calls `"host.park"` to synchronize at a `RaceBarrier`, then
///   attempts to publish `"wasm.late.svc"`.
pub(super) fn build_base_conformance_component(fingerprint: Option<u64>) -> Vec<u8> {
    let (fp_disc, fp_val) = match fingerprint {
        Some(fp) => (1_u32, fp),
        None => (0_u32, 0_u64),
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
    (type $d-log-level (enum "error" "warn" "info" "debug" "trace"))
    (export "log-level" (type $i-log-level (eq $d-log-level)))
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
  (alias export $types "log-level" (type $t-log-level))
  (alias export $types "close-reason" (type $t-close-reason))
  (alias export $types "service-envelope" (type $t-service-envelope))
  (alias export $types "event-envelope" (type $t-event-envelope))
  (alias export $types "portable-service-entry" (type $t-portable-service-entry))
  (alias export $types "plugin-error" (type $t-plugin-error))
  (alias export $types "plugin-descriptor" (type $t-plugin-descriptor))

  (import "cordis:plugin/host@0.4.0" (instance $host
    (export "codec" (type $h-codec (eq $t-codec)))
    (export "log-level" (type $h-log-level (eq $t-log-level)))
    (export "service-envelope" (type $h-service-envelope (eq $t-service-envelope)))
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
    (export "[method]context.call-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" (option u64))
      (param "codec" $h-codec)
      (param "method" string)
      (param "payload" (list u8))
      (result (result $h-service-envelope (error $h-plugin-error)))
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
    (export "[method]context.log" (func
      (param "self" (borrow $h-ctx))
      (param "level" $h-log-level)
      (param "target" string)
      (param "message" string)
    ))
  ))

  (alias export $host "context" (type $t-ctx))

  (core module $mem_mod
    (memory (export "memory") 4)
    (global $bump (mut i32) (i32.const 16384))
    (func (export "cabi_realloc") (param $old i32) (param $old_len i32) (param $align i32) (param $new_len i32) (result i32)
      (local $ptr i32)
      (local.set $ptr (i32.and (i32.add (global.get $bump) (i32.const 15)) (i32.const -16)))
      (global.set $bump (i32.add (local.get $ptr) (local.get $new_len)))
      (local.get $ptr)
    )
  )
  (core instance $mem_inst (instantiate $mem_mod))
  (alias core export $mem_inst "memory" (core memory $mem))
  (alias core export $mem_inst "cabi_realloc" (core func $realloc))

  (alias export $host "[method]context.provide-service" (func $f_provide))
  (alias export $host "[method]context.call-service" (func $f_call))
  (alias export $host "[method]context.emit-event" (func $f_emit))
  (alias export $host "[method]context.log" (func $f_log))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_call (canon lower (func $f_call) (memory $mem) (realloc $realloc)))
  (core func $c_emit (canon lower (func $f_emit) (memory $mem) (realloc $realloc)))
  (core func $c_log (canon lower (func $f_log) (memory $mem)))

  (core module $guest_mod
    (import "env" "memory" (memory 4))
    (import "host" "provide" (func $host_provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "call" (func $host_call (param i32 i32 i32 i32 i64 i32 i32 i32 i32 i32 i32)))
    (import "host" "emit" (func $host_emit (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64 i32)))
    (import "host" "log" (func $host_log (param i32 i32 i32 i32 i32 i32)))
    (data (i32.const 0) "wasm-conf-040")
    (data (i32.const 24) "Wasm Conf 0.4.0")
    (data (i32.const 48) "0.4.0")
    (data (i32.const 64) "\00\01\02\03")
    (data (i32.const 80) "wasm.conf.svc")
    (data (i32.const 104) "wasm.conf.ev")
    (data (i32.const 128) "wasm.late.svc")
    (data (i32.const 152) "host.park")
    (data (i32.const 168) "wasm.conf")
    (data (i32.const 184) "wasm-040-log-canary")
    (data (i32.const 216) "{{\"ok\":true}}")
    (data (i32.const 236) "\"ok\"")
    (data (i32.const 248) "cordis/invalid-arg")
    (data (i32.const 272) "cordis/internal")
    (data (i32.const 296) "depth exceeded 64")
    (data (i32.const 320) "status-probe")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 13))
      (i32.store (i32.const 608) (i32.const 24))
      (i32.store (i32.const 612) (i32.const 15))
      (i32.store (i32.const 616) (i32.const 48))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 64))
      (i32.store (i32.const 628) (i32.const 4))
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

    (func $setup (param $ctx i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (local $mode i32)
      (if (i32.gt_u (local.get $cfg_len) (i32.const 0))
        (then (local.set $mode (i32.load8_u (local.get $cfg_ptr))))
      )
      (if (i32.eq (local.get $mode) (i32.const 2))
        (then
          (call $host_emit
            (local.get $ctx) (i32.const 104) (i32.const 12)
            (i32.const 0) (i32.const 0)
            (i32.const 0)
            (i32.const 216) (i32.const 11)
            (i32.const 0) (i64.const 0)
            (i32.const 800))
          (call $host_log
            (local.get $ctx) (i32.const 2)
            (i32.const 168) (i32.const 9)
            (i32.const 184) (i32.const 19))
          (i32.store8 (i32.const 900) (i32.const 0))
          (return (i32.const 900))
        )
      )
      (if (i32.eq (local.get $mode) (i32.const 3))
        (then
          (call $host_call
            (local.get $ctx) (i32.const 152) (i32.const 9)
            (i32.const 0) (i64.const 0)
            (i32.const 0)
            (i32.const 168) (i32.const 4)
            (i32.const 216) (i32.const 11)
            (i32.const 800))
          (call $host_provide
            (local.get $ctx) (i32.const 128) (i32.const 13)
            (i32.const 0) (i64.const 0)
            (i32.const 64) (i32.const 1)
            (i32.const 1) (i32.const 840))
          (i32.store8 (i32.const 900) (i32.const 0))
          (return (i32.const 900))
        )
      )
      (call $host_provide
        (local.get $ctx) (i32.const 80) (i32.const 13)
        (i32.const {fp_disc}) (i64.const {fp_val})
        (i32.const 64) (i32.const 4)
        (i32.const 1) (i32.const 800))
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900)
    )

    (func (export "activate") (param $ctx i32) (param $c i32) (param $p i32) (param $l i32) (result i32)
      (call $setup (local.get $ctx) (local.get $p) (local.get $l))
    )

    (func (export "rehydrate") (param $ctx i32) (param $c i32) (param $p i32) (param $l i32) (result i32)
      (call $setup (local.get $ctx) (local.get $p) (local.get $l))
    )

    (func (export "invoke-service")
      (param $cb i32) (param $codec i32) (param $m_ptr i32) (param $m_len i32) (param $p_ptr i32) (param $p_len i32)
      (result i32)
      (local $m0 i32) (local $st i32) (local $i i32) (local $depth i32) (local $maxd i32) (local $ch i32)
      (if (i32.gt_u (local.get $m_len) (i32.const 0))
        (then (local.set $m0 (i32.load8_u (local.get $m_ptr))))
      )
      ;; 't' (116) => "trap"
      (if (i32.eq (local.get $m0) (i32.const 116))
        (then (unreachable))
      )
      ;; 'b' (98) => "bigerr" (> 64 KiB error message)
      (if (i32.eq (local.get $m0) (i32.const 98))
        (then
          (memory.fill (i32.const 180000) (i32.const 88) (i32.const 70000))
          (i32.store8 (i32.const 960) (i32.const 1))
          (i32.store8 (i32.const 964) (i32.const 9))
          (i32.store (i32.const 968) (i32.const 272))
          (i32.store (i32.const 972) (i32.const 15))
          (i32.store (i32.const 976) (i32.const 180000))
          (i32.store (i32.const 980) (i32.const 70000))
          (return (i32.const 960))
        )
      )
      ;; 's' (115) => "status": payload[0] = status u8, payload[1..] = code utf8
      (if (i32.eq (local.get $m0) (i32.const 115))
        (then
          (local.set $st (i32.load8_u (local.get $p_ptr)))
          (if (i32.eq (local.get $st) (i32.const 0))
            (then
              (i32.store8 (i32.const 960) (i32.const 0))
              (i32.store8 (i32.const 964) (local.get $codec))
              (i32.store (i32.const 968) (local.get $m_ptr))
              (i32.store (i32.const 972) (local.get $m_len))
              (i32.store (i32.const 976) (i32.const 236))
              (i32.store (i32.const 980) (i32.const 4))
              (return (i32.const 960))
            )
            (else
              (i32.store8 (i32.const 960) (i32.const 1))
              (i32.store8 (i32.const 964) (local.get $st))
              (i32.store (i32.const 968) (i32.add (local.get $p_ptr) (i32.const 1)))
              (i32.store (i32.const 972) (i32.sub (local.get $p_len) (i32.const 1)))
              (i32.store (i32.const 976) (i32.const 320))
              (i32.store (i32.const 980) (i32.const 12))
              (return (i32.const 960))
            )
          )
        )
      )
      ;; 'd' (100) => "depth": scan JSON '[' / ']' up to 64
      (if (i32.eq (local.get $m0) (i32.const 100))
        (then
          (block $done
            (loop $scan
              (br_if $done (i32.ge_u (local.get $i) (local.get $p_len)))
              (local.set $ch (i32.load8_u (i32.add (local.get $p_ptr) (local.get $i))))
              (if (i32.or (i32.eq (local.get $ch) (i32.const 91)) (i32.eq (local.get $ch) (i32.const 123)))
                (then
                  (local.set $depth (i32.add (local.get $depth) (i32.const 1)))
                  (if (i32.gt_u (local.get $depth) (local.get $maxd))
                    (then (local.set $maxd (local.get $depth)))
                  )
                )
              )
              (if (i32.or (i32.eq (local.get $ch) (i32.const 93)) (i32.eq (local.get $ch) (i32.const 125)))
                (then (local.set $depth (i32.sub (local.get $depth) (i32.const 1))))
              )
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br $scan)
            )
          )
          (if (i32.gt_u (local.get $maxd) (i32.const 64))
            (then
              (i32.store8 (i32.const 960) (i32.const 1))
              (i32.store8 (i32.const 964) (i32.const 1))
              (i32.store (i32.const 968) (i32.const 248))
              (i32.store (i32.const 972) (i32.const 18))
              (i32.store (i32.const 976) (i32.const 296))
              (i32.store (i32.const 980) (i32.const 17))
              (return (i32.const 960))
            )
          )
        )
      )
      ;; default ("echo"): return exact (codec, method, payload)
      (i32.store8 (i32.const 960) (i32.const 0))
      (i32.store8 (i32.const 964) (local.get $codec))
      (i32.store (i32.const 968) (local.get $m_ptr))
      (i32.store (i32.const 972) (local.get $m_len))
      (i32.store (i32.const 976) (local.get $p_ptr))
      (i32.store (i32.const 980) (local.get $p_len))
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

    (func (export "dispose") (param i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0))
      (i32.const 1100)
    )
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "provide" (func $c_provide))
      (export "call" (func $c_call))
      (export "emit" (func $c_emit))
      (export "log" (func $c_log))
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
"#
    );
    wat::parse_str(&wat_src).expect("valid base Wasm 0.4.0 conformance component")
}
