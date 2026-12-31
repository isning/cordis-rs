//! `StreamConformance` implementation for [`WasmComponent040Driver`].

use std::sync::Arc;

use cordis_core::Context as CoreContext;
use cordis_core::service::{PortableContract, PortableServiceFailure, ServiceName};
use cordis_executor::{
    CodecId, CodecRequest, CodecResponse, CodecSet, WasmComponentDefinition, WasmtimeExecutor,
    install_native_bridge, provide_codec_service,
};
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::core_bridge::{CallPortableRequest, NativeBridgeService};
use cordis_plugin_abi::stabby_v1::AbiEnvelope;
use cordis_plugin_abi::v1::{AbiOutcome, AbiStatusCode, MAX_STREAM_CREDIT, WireCodec};
use parking_lot::Mutex;

use super::super::conformance_driver::{
    ConformanceFuture, StreamConformance, TransferFaultCase, TransferFaultKind, build_canary_frame,
    verify_canary_frame,
};
use super::super::harness::RaceBarrier;
use super::{WasmComponent040Driver, spawn_bridged_caller, spawn_foreign_host, wasm_authority};

/// Builds a `cordis:plugin@0.4.0` stream producer component publishing `"wconf.stream"`:
/// - `method == "open"`: opens a stream with `credit = u32::from_le_bytes(payload[0..4])`,
///   retains `tx` in Wasm linear-memory global `$saved_tx`, exports `rx` via
///   `stream-rx.export()`, and returns `[rx_handle_le8, transfer_token_le8]` (`16` bytes)
///   (or returns `plugin-error` if `stream-open` failed, e.g. `65_537` overflow).
/// - `method == "send"`: sends `payload` on `$saved_tx`.
/// - `method == "close_tx"`: closes `$saved_tx`.
/// - `method == "rollback"`: opens stream, exports `rx`, then calls `context.rollback-stream-rx`
///   and returns `[rx_handle_le8, transfer_token_le8]`.
/// - `method == "trap_export"`: opens stream, exports `rx`, stores `(rx, token)` into host
///   recorder `"host.xrec"`, then traps (`unreachable`) before returning!
fn build_wasm_stream_component() -> Vec<u8> {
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
    (export "stream-tx" (type $h-tx (sub resource)))
    (export "stream-rx" (type $h-rx (sub resource)))
    (type $d-stream-pair (record (field "tx" (own $h-tx)) (field "rx" (own $h-rx))))
    (export "stream-pair" (type $h-stream-pair (eq $d-stream-pair)))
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
    (export "[method]context.stream-open" (func
      (param "self" (borrow $h-ctx))
      (param "initial-credit" u32)
      (result (result $h-stream-pair (error $h-plugin-error)))
    ))
    (export "[method]context.rollback-stream-rx" (func
      (param "self" (borrow $h-ctx))
      (param "rx-handle" u64)
      (param "transfer-token" u64)
      (result (result (error $h-plugin-error)))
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
    (export "[method]stream-rx.export" (func
      (param "self" (borrow $h-rx))
      (result (result (tuple u64 u64) (error $h-plugin-error)))
    ))
  ))
  (alias export $host "context" (type $t-ctx))
  (alias export $host "stream-rx" (type $t-rx))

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
  (alias export $host "[method]context.call-service" (func $f_call))
  (alias export $host "[method]context.stream-open" (func $f_open))
  (alias export $host "[method]context.rollback-stream-rx" (func $f_rollback))
  (alias export $host "[method]stream-tx.send" (func $f_tx_send))
  (alias export $host "[method]stream-tx.close" (func $f_tx_close))
  (alias export $host "[method]stream-rx.export" (func $f_rx_export))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_call (canon lower (func $f_call) (memory $mem) (realloc $realloc)))
  (core func $c_open (canon lower (func $f_open) (memory $mem) (realloc $realloc)))
  (core func $c_rollback (canon lower (func $f_rollback) (memory $mem) (realloc $realloc)))
  (core func $c_tx_send (canon lower (func $f_tx_send) (memory $mem) (realloc $realloc)))
  (core func $c_tx_close (canon lower (func $f_tx_close) (memory $mem) (realloc $realloc)))
  (core func $c_rx_export (canon lower (func $f_rx_export) (memory $mem) (realloc $realloc)))
  (core func $c_rx_drop (canon resource.drop $t-rx))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide" (func $host_provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "call" (func $host_call (param i32 i32 i32 i32 i64 i32 i32 i32 i32 i32 i32)))
    (import "host" "open" (func $host_open (param i32 i32 i32)))
    (import "host" "rollback" (func $host_rollback (param i32 i64 i64 i32)))
    (import "host" "tx-send" (func $host_tx_send (param i32 i32 i32 i32 i32)))
    (import "host" "tx-close" (func $host_tx_close (param i32 i32)))
    (import "host" "rx-export" (func $host_rx_export (param i32 i32)))
    (import "host" "rx-drop" (func $host_rx_drop (param i32)))

    (global $root_ctx (mut i32) (i32.const 0))
    (global $saved_tx (mut i32) (i32.const 0))

    (data (i32.const 0) "wasm-str-guest")
    (data (i32.const 24) "Wasm Str Guest")
    (data (i32.const 48) "0.4.0")
    (data (i32.const 64) "\00\01\02\03")
    (data (i32.const 80) "wconf.stream")
    (data (i32.const 104) "host.xrec")
    (data (i32.const 120) "rec")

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
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900))

    (func (export "rehydrate") (param i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 900) (i32.const 0)) (i32.const 900))

    (func $forward_err (param $src i32) (result i32)
      (i32.store8 (i32.const 960) (i32.const 1))
      (i32.store8 (i32.const 964) (i32.load8_u (i32.add (local.get $src) (i32.const 4))))
      (i32.store (i32.const 968) (i32.load (i32.add (local.get $src) (i32.const 8))))
      (i32.store (i32.const 972) (i32.load (i32.add (local.get $src) (i32.const 12))))
      (i32.store (i32.const 976) (i32.load (i32.add (local.get $src) (i32.const 16))))
      (i32.store (i32.const 980) (i32.load (i32.add (local.get $src) (i32.const 20))))
      (i32.const 960))

    (func (export "invoke-service")
      (param $cb i32) (param $codec i32) (param $m_ptr i32) (param $m_len i32) (param $p_ptr i32) (param $p_len i32)
      (result i32)
      (local $m0 i32) (local $credit i32) (local $rx_res i32) (local $rx_h i64) (local $tok i64)
      (local.set $m0 (i32.load8_u (local.get $m_ptr)))

      ;; 's' (115) => "send": send raw payload bytes on $saved_tx
      (if (i32.eq (local.get $m0) (i32.const 115))
        (then
          (call $host_tx_send (global.get $saved_tx) (local.get $codec) (local.get $p_ptr) (local.get $p_len) (i32.const 1200))
          (if (i32.ne (i32.load8_u (i32.const 1200)) (i32.const 0))
            (then (return (call $forward_err (i32.const 1200)))))
          (i32.store8 (i32.const 960) (i32.const 0))
          (i32.store8 (i32.const 964) (local.get $codec))
          (i32.store (i32.const 968) (local.get $m_ptr))
          (i32.store (i32.const 972) (local.get $m_len))
          (i32.store (i32.const 976) (i32.const 120))
          (i32.store (i32.const 980) (i32.const 0))
          (return (i32.const 960))
        )
      )

      ;; 'c' (99) => "close_tx"
      (if (i32.eq (local.get $m0) (i32.const 99))
        (then
          (call $host_tx_close (global.get $saved_tx) (i32.const 1200))
          (i32.store8 (i32.const 960) (i32.const 0))
          (i32.store8 (i32.const 964) (local.get $codec))
          (i32.store (i32.const 968) (local.get $m_ptr))
          (i32.store (i32.const 972) (local.get $m_len))
          (i32.store (i32.const 976) (i32.const 120))
          (i32.store (i32.const 980) (i32.const 0))
          (return (i32.const 960))
        )
      )

      ;; 'o' (111) = "open", 'r' (114) = "rollback", 't' (116) = "trap_export"
      (local.set $credit (i32.load (local.get $p_ptr)))
      (call $host_open (global.get $root_ctx) (local.get $credit) (i32.const 1200))
      (if (i32.ne (i32.load8_u (i32.const 1200)) (i32.const 0))
        (then (return (call $forward_err (i32.const 1200)))))
      (global.set $saved_tx (i32.load (i32.const 1204)))
      (local.set $rx_res (i32.load (i32.const 1208)))
      (call $host_rx_export (local.get $rx_res) (i32.const 1248))
      (local.set $rx_h (i64.load (i32.const 1256)))
      (local.set $tok (i64.load (i32.const 1264)))
      (call $host_rx_drop (local.get $rx_res))

      (i64.store (i32.const 940) (local.get $rx_h))
      (i64.store (i32.const 948) (local.get $tok))

      (if (i32.eq (local.get $m0) (i32.const 114))
        (then
          (call $host_rollback (global.get $root_ctx) (local.get $rx_h) (local.get $tok) (i32.const 1280))
        )
      )
      (if (i32.eq (local.get $m0) (i32.const 116))
        (then
          (call $host_call
            (global.get $root_ctx) (i32.const 104) (i32.const 9)
            (i32.const 0) (i64.const 0)
            (i32.const 2)
            (i32.const 120) (i32.const 3)
            (i32.const 940) (i32.const 16)
            (i32.const 1312))
          (unreachable)
        )
      )

      (i32.store8 (i32.const 960) (i32.const 0))
      (i32.store8 (i32.const 964) (local.get $codec))
      (i32.store (i32.const 968) (local.get $m_ptr))
      (i32.store (i32.const 972) (local.get $m_len))
      (i32.store (i32.const 976) (i32.const 940))
      (i32.store (i32.const 980) (i32.const 16))
      (i32.const 960))

    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1024) (i32.const 0)) (i32.store8 (i32.const 1032) (i32.const 0)) (i32.const 1024))
    (func (export "on-portable-service-change") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0)) (i32.const 1100))
    (func (export "dispose") (param i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0)) (i32.const 1100))
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "provide" (func $c_provide))
      (export "call" (func $c_call))
      (export "open" (func $c_open))
      (export "rollback" (func $c_rollback))
      (export "tx-send" (func $c_tx_send))
      (export "tx-close" (func $c_tx_close))
      (export "rx-export" (func $c_rx_export))
      (export "rx-drop" (func $c_rx_drop))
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
    wat::parse_str(wat_src).expect("valid Wasm 0.4.0 stream conformance component")
}

impl StreamConformance for WasmComponent040Driver {
    fn verify_backpressure_blocks_at_frame_5_and_delivers_exact_256_canary_frames(
        &self,
    ) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (cons_fiber, cons_ctx) = spawn_bridged_caller(&root, "wasm.str.cons").await;

            let def = WasmComponentDefinition::from_bytes(
                "wasm.str.prov",
                "wasm.str.prov",
                build_wasm_stream_component(),
            )
            .unwrap()
            .with_authority(wasm_authority("wasm.str.prov", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            let open_env = match bridge
                .ops()
                .call_portable(
                    &cons_ctx,
                    CallPortableRequest {
                        name: "wconf.stream",
                        contract_fingerprint: None,
                        codec: WireCodec::Rkyv,
                        method: "open",
                        payload: AbiBytes::from_slice(&4_u32.to_le_bytes()),
                    },
                )
                .await
            {
                AbiOutcome::Ok(env) => env,
                other => panic!("wasm stream open failed: {other:?}"),
            };
            let raw = open_env.payload.as_slice();
            let rx_handle = u64::from_le_bytes(raw[0..8].try_into().unwrap());
            let token = u64::from_le_bytes(raw[8..16].try_into().unwrap());
            bridge
                .ops()
                .stream_claim_rx(&cons_ctx, rx_handle, token)
                .expect("claim exported Wasm stream RX");

            let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sent_bg = Arc::clone(&sent);
            let bridge_bg = Arc::clone(&bridge);
            let cons_bg = cons_ctx.clone();
            let four_sent = RaceBarrier::new("wasm_040_four_frames_sent");
            let four_sent_bg = four_sent.clone();

            let producer = tokio::spawn(async move {
                for seq in 0..256_u32 {
                    let frame = build_canary_frame(seq);
                    let res = bridge_bg
                        .ops()
                        .call_portable(
                            &cons_bg,
                            CallPortableRequest {
                                name: "wconf.stream",
                                contract_fingerprint: None,
                                codec: WireCodec::Rkyv,
                                method: "send",
                                payload: AbiBytes::from_slice(&frame),
                            },
                        )
                        .await;
                    assert!(matches!(res, AbiOutcome::Ok(_)));
                    sent_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if seq == 3 {
                        four_sent_bg.arrive_and_wait().await;
                    }
                }
                let _ = bridge_bg
                    .ops()
                    .call_portable(
                        &cons_bg,
                        CallPortableRequest {
                            name: "wconf.stream",
                            contract_fingerprint: None,
                            codec: WireCodec::Rkyv,
                            method: "close_tx",
                            payload: AbiBytes::EMPTY,
                        },
                    )
                    .await;
            });

            four_sent.wait_arrived().await;
            assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 4);
            four_sent.release();
            tokio::task::yield_now().await;
            assert_eq!(
                sent.load(std::sync::atomic::Ordering::SeqCst),
                4,
                "5th Wasm stream frame must block under initial_credit = 4 backpressure"
            );

            for expected_seq in 0..256_u32 {
                let env = match bridge.ops().stream_recv(&cons_ctx, rx_handle).await {
                    AbiOutcome::Ok(opt) => Option::<AbiEnvelope>::from(opt).expect("canary frame"),
                    other => panic!("stream_recv failed at {expected_seq}: {other:?}"),
                };
                assert!(
                    verify_canary_frame(expected_seq, env.payload.as_slice()),
                    "corrupted Wasm canary frame at seq={expected_seq}"
                );
                if (expected_seq + 1) % 4 == 0 && (expected_seq + 1) < 256 {
                    bridge.ops().stream_grant(&cons_ctx, rx_handle, 4).unwrap();
                }
            }

            producer.await.unwrap();
            let eof = bridge.ops().stream_recv(&cons_ctx, rx_handle).await;
            assert!(
                matches!(eof, AbiOutcome::Ok(opt) if Option::<AbiEnvelope>::from(opt).is_none())
            );
            let _ = bridge.ops().stream_close(&cons_ctx, rx_handle);

            cons_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_max_stream_credit_65536_overflow_rejected(&self) -> ConformanceFuture<'_> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (cons_fiber, cons_ctx) = spawn_bridged_caller(&root, "wasm.credit.c").await;

            let def = WasmComponentDefinition::from_bytes(
                "wasm.credit.p",
                "wasm.credit.p",
                build_wasm_stream_component(),
            )
            .unwrap()
            .with_authority(wasm_authority("wasm.credit.p", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            let overflow = (MAX_STREAM_CREDIT + 1).to_le_bytes();
            let out = bridge
                .ops()
                .call_portable(
                    &cons_ctx,
                    CallPortableRequest {
                        name: "wconf.stream",
                        contract_fingerprint: None,
                        codec: WireCodec::Rkyv,
                        method: "open",
                        payload: AbiBytes::from_slice(&overflow),
                    },
                )
                .await;
            match out {
                AbiOutcome::Err(e) => assert_eq!(e.status, AbiStatusCode::QuotaExceeded),
                other => panic!("expected QuotaExceeded on 65_537 credit, got {other:?}"),
            }

            cons_fiber.dispose().await.unwrap();
            handle.dispose().await.unwrap();
        })
    }

    fn verify_transfer_fault_case<'a>(
        &'a self,
        case: &'a TransferFaultCase,
    ) -> ConformanceFuture<'a> {
        Box::pin(async move {
            let executor = WasmtimeExecutor::new().unwrap();
            let root = CoreContext::new();
            let _bridge_guard = install_native_bridge(&root).unwrap();
            let bridge = root.try_service::<NativeBridgeService>().unwrap();
            let (cons_fiber, cons_ctx) = spawn_bridged_caller(&root, "wasm.xf.cons").await;
            let (att_fiber, att_ctx) = spawn_bridged_caller(&root, "wasm.xf.att").await;
            let (host_fiber, host_ctx) = spawn_foreign_host(&root, "wasm.xf.host", true).await;

            let recorded = Arc::new(Mutex::new(None::<(u64, u64)>));
            let recorded_cb = Arc::clone(&recorded);
            let rec_contract = PortableContract::new(
                "cordis.portable",
                "codec-v1",
                "host.xrec",
                "1.0.0",
                [0u8; 32],
            )
            .unwrap();
            let rec_pub = provide_codec_service(
                &host_ctx,
                ServiceName::new("host.xrec"),
                rec_contract,
                CodecSet::single(CodecId::Rkyv),
                None,
                move |req: CodecRequest| {
                    let rx = u64::from_le_bytes(req.payload[0..8].try_into().unwrap());
                    let tok = u64::from_le_bytes(req.payload[8..16].try_into().unwrap());
                    *recorded_cb.lock() = Some((rx, tok));
                    Box::pin(async move {
                        Ok::<_, PortableServiceFailure>(CodecResponse {
                            codec: CodecId::Rkyv,
                            payload: Vec::new(),
                        })
                    })
                },
            )
            .unwrap();

            let def = WasmComponentDefinition::from_bytes(
                "wasm.xf.prov",
                "wasm.xf.prov",
                build_wasm_stream_component(),
            )
            .unwrap()
            .with_authority(wasm_authority("wasm.xf.prov", &[]));
            let handle = root
                .spawn(executor.prepare_plugin(def).unwrap())
                .await
                .unwrap();

            match case.fault_injection {
                TransferFaultKind::None => {
                    let env = match bridge
                        .ops()
                        .call_portable(
                            &cons_ctx,
                            CallPortableRequest {
                                name: "wconf.stream",
                                contract_fingerprint: None,
                                codec: WireCodec::Rkyv,
                                method: "open",
                                payload: AbiBytes::from_slice(&2_u32.to_le_bytes()),
                            },
                        )
                        .await
                    {
                        AbiOutcome::Ok(env) => env,
                        other => panic!("open failed: {other:?}"),
                    };
                    let rx_h = u64::from_le_bytes(env.payload.as_slice()[0..8].try_into().unwrap());
                    let tok = u64::from_le_bytes(env.payload.as_slice()[8..16].try_into().unwrap());
                    bridge.ops().stream_claim_rx(&cons_ctx, rx_h, tok).unwrap();
                    let send_ok = bridge
                        .ops()
                        .call_portable(
                            &cons_ctx,
                            CallPortableRequest {
                                name: "wconf.stream",
                                contract_fingerprint: None,
                                codec: WireCodec::Rkyv,
                                method: "send",
                                payload: AbiBytes::from_slice(b"ok"),
                            },
                        )
                        .await;
                    assert!(matches!(send_ok, AbiOutcome::Ok(_)));
                    assert!(!case.expect_sender_observes_closed);
                    bridge.ops().stream_close(&cons_ctx, rx_h).unwrap();
                }
                TransferFaultKind::FailTrailingFieldEncode => {
                    let env = match bridge
                        .ops()
                        .call_portable(
                            &cons_ctx,
                            CallPortableRequest {
                                name: "wconf.stream",
                                contract_fingerprint: None,
                                codec: WireCodec::Rkyv,
                                method: "rollback",
                                payload: AbiBytes::from_slice(&2_u32.to_le_bytes()),
                            },
                        )
                        .await
                    {
                        AbiOutcome::Ok(env) => env,
                        other => panic!("rollback probe failed: {other:?}"),
                    };
                    let rx_h = u64::from_le_bytes(env.payload.as_slice()[0..8].try_into().unwrap());
                    let tok = u64::from_le_bytes(env.payload.as_slice()[8..16].try_into().unwrap());
                    assert!(bridge.ops().stream_claim_rx(&cons_ctx, rx_h, tok).is_err());
                    let send_res = bridge
                        .ops()
                        .call_portable(
                            &cons_ctx,
                            CallPortableRequest {
                                name: "wconf.stream",
                                contract_fingerprint: None,
                                codec: WireCodec::Rkyv,
                                method: "send",
                                payload: AbiBytes::from_slice(b"closed"),
                            },
                        )
                        .await;
                    assert_eq!(
                        matches!(send_res, AbiOutcome::Err(_)),
                        case.expect_sender_observes_closed
                    );
                }
                TransferFaultKind::PanicAfterExportBeforeReturn => {
                    let trap_res = bridge
                        .ops()
                        .call_portable(
                            &cons_ctx,
                            CallPortableRequest {
                                name: "wconf.stream",
                                contract_fingerprint: None,
                                codec: WireCodec::Rkyv,
                                method: "trap_export",
                                payload: AbiBytes::from_slice(&2_u32.to_le_bytes()),
                            },
                        )
                        .await;
                    assert!(matches!(trap_res, AbiOutcome::Err(_)));
                    let (rx_h, tok) = recorded.lock().expect("captured exported rx before trap");
                    handle.dispose().await.unwrap();
                    assert!(
                        bridge.ops().stream_claim_rx(&cons_ctx, rx_h, tok).is_err(),
                        "disposed/trapped Wasm generation must reclaim unclaimed in-transit export"
                    );
                    rec_pub.remove().unwrap();
                    host_fiber.dispose().await.unwrap();
                    att_fiber.dispose().await.unwrap();
                    cons_fiber.dispose().await.unwrap();
                    return;
                }
                TransferFaultKind::CrossFiberForgedClaim => {
                    let env = match bridge
                        .ops()
                        .call_portable(
                            &cons_ctx,
                            CallPortableRequest {
                                name: "wconf.stream",
                                contract_fingerprint: None,
                                codec: WireCodec::Rkyv,
                                method: "open",
                                payload: AbiBytes::from_slice(&2_u32.to_le_bytes()),
                            },
                        )
                        .await
                    {
                        AbiOutcome::Ok(env) => env,
                        other => panic!("open failed: {other:?}"),
                    };
                    let rx_h = u64::from_le_bytes(env.payload.as_slice()[0..8].try_into().unwrap());
                    let tok = u64::from_le_bytes(env.payload.as_slice()[8..16].try_into().unwrap());
                    assert!(
                        bridge
                            .ops()
                            .stream_claim_rx(&att_ctx, rx_h, tok ^ 0xCAFE_BABE)
                            .is_err(),
                        "forged token claim must fail closed"
                    );
                    handle.dispose().await.unwrap();
                    assert!(bridge.ops().stream_claim_rx(&cons_ctx, rx_h, tok).is_err());
                    rec_pub.remove().unwrap();
                    host_fiber.dispose().await.unwrap();
                    att_fiber.dispose().await.unwrap();
                    cons_fiber.dispose().await.unwrap();
                    return;
                }
            }

            assert_eq!(case.expect_active_streams_after_call, 0);
            handle.dispose().await.unwrap();
            rec_pub.remove().unwrap();
            host_fiber.dispose().await.unwrap();
            att_fiber.dispose().await.unwrap();
            cons_fiber.dispose().await.unwrap();
        })
    }
}
