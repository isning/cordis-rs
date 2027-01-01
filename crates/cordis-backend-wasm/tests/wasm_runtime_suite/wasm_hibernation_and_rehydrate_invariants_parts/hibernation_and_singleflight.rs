//! 4-section table-driven tests for transactional Wasm Store hibernation,
//! partial-rehydrate `RehydrateLog` rollback, multi-error LIFO teardown
//! aggregation, and 8-way single-flight `.cwasm` compilation with `NoFollow`
//! cache I/O.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cordis_backend_wasm::{
    WasmArtifactKind, WasmComponentDefinition, WasmLoadError, WasmtimeExecutor,
};
use cordis_core::service::{PortableContract, PortableServiceFailure, ServiceName};
use cordis_core::{Context as CoreContext, FiberState};
use cordis_foreign::{
    CodecId, CodecRequest, CodecResponse, CodecSet, ForeignInstance, PluginExecutor,
    bind_codec_service, provide_codec_service,
};

use super::{build_stateful_wit_component, capture_foreign_context, standard_test_authority};
use crate::harness::{self, cordis_test};

// ============================================================================
// Section 1: Helpers & Builders
// ============================================================================

/// Builds a `cordis:plugin@0.4.0` component supporting three fault/state modes
/// driven by `mode`:
/// - `mode = 1`: opens a stream and calls `stream-rx.export()` during `activate`
///   without claiming or rolling back yet (leaving an in-transit export active),
///   and registers `"wasm.hlog"`.
/// - `mode = 2`: registers `"wasm.hlog"` in `activate`; during `rehydrate`,
///   opens a stream + exports RX (`RehydrateLog` entries), then calls host
///   control service `"host.rctl"` — trapping (`unreachable`) if the first reply
///   byte is `'F'` (`70`) and succeeding when `'O'` (`79`).
/// - `mode = 3`: registers `"wasm.hlog"` in `activate`; `dispose` returns an
///   explicit `plugin-error` (`code = "guest/dispose-err"`).
fn build_hibernation_fault_component(mode: u8) -> Vec<u8> {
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
    (export "[method]stream-rx.export" (func
      (param "self" (borrow $h-rx))
      (result (result (tuple u64 u64) (error $h-plugin-error)))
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

  (alias export $host "[method]context.provide-service" (func $f_provide))
  (alias export $host "[method]context.call-service" (func $f_call))
  (alias export $host "[method]context.stream-open" (func $f_stream_open))
  (alias export $host "[method]stream-rx.export" (func $f_rx_export))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core func $c_call (canon lower (func $f_call) (memory $mem) (realloc $realloc)))
  (core func $c_stream_open (canon lower (func $f_stream_open) (memory $mem) (realloc $realloc)))
  (core func $c_rx_export (canon lower (func $f_rx_export) (memory $mem) (realloc $realloc)))

  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide" (func $host_provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (import "host" "call" (func $host_call (param i32 i32 i32 i32 i64 i32 i32 i32 i32 i32 i32)))
    (import "host" "stream-open" (func $host_stream_open (param i32 i32 i32)))
    (import "host" "rx-export" (func $host_rx_export (param i32 i32)))
    (global $rehydrated (mut i32) (i32.const 0))
    (global $calls (mut i32) (i32.const 0))
    (data (i32.const 0) "hib-fault-guest")
    (data (i32.const 24) "Hib Fault Guest")
    (data (i32.const 48) "0.4.0")
    (data (i32.const 120) "wasm.hlog")
    (data (i32.const 140) "host.rctl")
    (data (i32.const 160) "\00")
    (data (i32.const 180) "ping")
    (data (i32.const 200) "{{}}")
    (data (i32.const 220) "guest/dispose-err")
    (data (i32.const 248) "guest dispose hook failed")

    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 15))
      (i32.store (i32.const 608) (i32.const 24))
      (i32.store (i32.const 612) (i32.const 15))
      (i32.store (i32.const 616) (i32.const 48))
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
      (call $host_provide
        (local.get $ctx)
        (i32.const 120) (i32.const 9)
        (i32.const 0) (i64.const 0)
        (i32.const 160) (i32.const 1)
        (i32.const 1)
        (i32.const 800))
      (if (i32.eq (i32.const {mode}) (i32.const 1))
        (then
          (call $host_stream_open (local.get $ctx) (i32.const 4) (i32.const 832))
          (call $host_rx_export (i32.load (i32.const 840)) (i32.const 864))
        )
      )
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900)
    )

    (func (export "rehydrate") (param $ctx i32) (param $codec i32) (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
      (local $reply_ptr i32)
      (if (i32.eq (i32.const {mode}) (i32.const 2))
        (then
          ;; Step 1: allocate new stream + in-transit RX export tracked in RehydrateLog.
          (call $host_stream_open (local.get $ctx) (i32.const 4) (i32.const 832))
          (call $host_rx_export (i32.load (i32.const 840)) (i32.const 864))
          ;; Step 2: consult host control service; trap on `"F"` (`34, 70, 34`).
          (call $host_call
            (local.get $ctx)
            (i32.const 140) (i32.const 9)
            (i32.const 0) (i64.const 0)
            (i32.const 0)
            (i32.const 180) (i32.const 4)
            (i32.const 200) (i32.const 2)
            (i32.const 1200))
          (if (i32.ne (i32.load8_u (i32.const 1200)) (i32.const 0))
            (then (unreachable))
          )
          (local.set $reply_ptr (i32.load (i32.const 1216)))
          (if (i32.eq (i32.load8_u (i32.add (local.get $reply_ptr) (i32.const 1))) (i32.const 70))
            (then (unreachable))
          )
        )
      )
      (global.set $rehydrated (i32.const 1))
      (i32.store8 (i32.const 900) (i32.const 0))
      (i32.const 900)
    )

    (func (export "invoke-service")
      (param $cb_id i32) (param $codec i32) (param $m_ptr i32) (param $m_len i32) (param $p_ptr i32) (param $p_len i32)
      (result i32)
      (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
      (i32.store8 (i32.const 940) (global.get $rehydrated))
      (i32.store8 (i32.const 941) (global.get $calls))
      (i32.store8 (i32.const 960) (i32.const 0))
      (i32.store8 (i32.const 964) (local.get $codec))
      (i32.store (i32.const 968) (i32.const 180))
      (i32.store (i32.const 972) (i32.const 4))
      (i32.store (i32.const 976) (i32.const 940))
      (i32.store (i32.const 980) (i32.const 2))
      (i32.const 960)
    )

    (func (export "invoke-event")
      (param i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1024) (i32.const 0))
      (i32.store8 (i32.const 1032) (i32.const 0))
      (i32.const 1024)
    )

    (func (export "on-portable-service-change")
      (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0))
      (i32.const 1100)
    )

    (func (export "dispose") (param $reason i32) (result i32)
      (if (result i32) (i32.eq (i32.const {mode}) (i32.const 3))
        (then
          (i32.store8 (i32.const 1300) (i32.const 1))
          (i32.store8 (i32.const 1304) (i32.const 9))
          (i32.store (i32.const 1308) (i32.const 220))
          (i32.store (i32.const 1312) (i32.const 17))
          (i32.store (i32.const 1316) (i32.const 248))
          (i32.store (i32.const 1320) (i32.const 25))
          (i32.const 1300)
        )
        (else
          (i32.store8 (i32.const 1100) (i32.const 0))
          (i32.const 1100)
        )
      )
    )
  )

  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance
      (export "provide" (func $c_provide))
      (export "call" (func $c_call))
      (export "stream-open" (func $c_stream_open))
      (export "rx-export" (func $c_rx_export))
    ))
  ))

  (func $l_descriptor (result $t-plugin-descriptor)
    (canon lift (core func $guest_inst "descriptor") (memory $mem) (realloc $realloc)))
  (func $l_activate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "activate") (memory $mem) (realloc $realloc)))
  (func $l_rehydrate (param "ctx" (own $t-ctx)) (param "config-codec" $t-codec) (param "config" (list u8)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "rehydrate") (memory $mem) (realloc $realloc)))
  (func $l_invoke_service (param "callback-id" u32) (param "request" $t-service-envelope) (result (result $t-service-envelope (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-service") (memory $mem) (realloc $realloc)))
  (func $l_invoke_event (param "callback-id" u32) (param "event" $t-event-envelope) (result (result (option $t-event-envelope) (error $t-plugin-error)))
    (canon lift (core func $guest_inst "invoke-event") (memory $mem) (realloc $realloc)))
  (func $l_on_portable_service_change (param "callback-id" u32) (param "service-name" string) (param "entry" (option $t-portable-service-entry)) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "on-portable-service-change") (memory $mem) (realloc $realloc)))
  (func $l_dispose (param "reason" $t-close-reason) (result (result (error $t-plugin-error)))
    (canon lift (core func $guest_inst "dispose") (memory $mem) (realloc $realloc)))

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
    wat::parse_str(&wat_src).expect("valid hibernation fault WIT 0.4.0 component")
}

// ============================================================================
// Section 2: HibernationCase State & Fault Table
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum HibernationFaultKind {
    MissingRehydrateExport,
    InTransitStreamExportSkipsHibernation,
    PartialRehydrateTrapPreservesPreHibernationService,
    MultiErrorTeardownAggregatesAllFailures,
}

struct HibernationCase {
    name: &'static str,
    fault: HibernationFaultKind,
}

const HIBERNATION_CASES: &[HibernationCase] = &[
    HibernationCase {
        name: "missing_rehydrate_export_fails_closed_at_instantiate",
        fault: HibernationFaultKind::MissingRehydrateExport,
    },
    HibernationCase {
        name: "in_transit_stream_rx_export_skips_idle_hibernation",
        fault: HibernationFaultKind::InTransitStreamExportSkipsHibernation,
    },
    HibernationCase {
        name: "partial_rehydrate_trap_rolls_back_only_new_entries_and_preserves_service",
        fault: HibernationFaultKind::PartialRehydrateTrapPreservesPreHibernationService,
    },
    HibernationCase {
        name: "multi_error_lifo_teardown_aggregates_all_failures_without_truncation",
        fault: HibernationFaultKind::MultiErrorTeardownAggregatesAllFailures,
    },
];

cordis_test!(
    timeout_ms = 60_000,
    async fn hibernation_state_machine_and_rehydrate_rollback_table_holds() {
        for case in HIBERNATION_CASES {
            match case.fault {
                HibernationFaultKind::MissingRehydrateExport => {
                    let executor = WasmtimeExecutor::new().expect("executor");
                    let wasm = build_stateful_wit_component("wasm.nore", false);
                    let def = WasmComponentDefinition::from_bytes(
                        "hib.norehydrate",
                        "hib.norehydrate",
                        wasm,
                    )
                    .expect("component def")
                    .with_hibernatable(true)
                    .with_authority(standard_test_authority("hib.norehydrate", &[]));
                    let root = CoreContext::new();
                    let err = root
                        .spawn(executor.prepare_plugin(def).expect("prepare"))
                        .await
                        .expect_err(
                            "missing 0.4.0 rehydrate export must fail closed at instantiate",
                        );
                    assert!(
                        err.to_string().contains("rehydrate")
                            || err.to_string().contains("instantiate"),
                        "case `{}`: unexpected error `{err}`",
                        case.name
                    );
                    assert_eq!(executor.live_store_count(), 0);
                    assert_eq!(executor.hibernated_plugin_count(), 0);
                }
                HibernationFaultKind::InTransitStreamExportSkipsHibernation => {
                    let executor = WasmtimeExecutor::new().expect("executor");
                    let wasm = build_hibernation_fault_component(1);
                    let def =
                        WasmComponentDefinition::from_bytes("hib.intransit", "hib.intransit", wasm)
                            .expect("component def")
                            .with_hibernatable(true)
                            .with_authority(standard_test_authority("hib.intransit", &[]));
                    let root = CoreContext::new();
                    let handle = root
                        .spawn(executor.prepare_plugin(def).expect("prepare"))
                        .await
                        .expect("spawn in-transit exporter");
                    assert_eq!(handle.state(), FiberState::Active);
                    assert_eq!(executor.live_store_count(), 1);

                    // `!in_transit_exports.is_empty()` must skip hibernation so the
                    // unclaimed stream export token stays live until claimed or closed.
                    let evicted = executor.hibernate_idle_plugins(Duration::ZERO).await;
                    assert_eq!(
                        evicted, 0,
                        "case `{}`: plugin with in-transit stream-rx export must not hibernate",
                        case.name
                    );
                    assert_eq!(executor.live_store_count(), 1);
                    assert_eq!(executor.hibernated_plugin_count(), 0);

                    handle.dispose().await.expect("dispose in-transit exporter");
                    assert_eq!(executor.live_store_count(), 0);
                    assert_eq!(executor.hibernated_plugin_count(), 0);
                }
                HibernationFaultKind::PartialRehydrateTrapPreservesPreHibernationService => {
                    let executor = WasmtimeExecutor::new().expect("executor");
                    let root = CoreContext::new();
                    let (host_fiber, host_ctx) = capture_foreign_context(&root).await;

                    let attempts = Arc::new(AtomicUsize::new(0));
                    let attempts_cb = Arc::clone(&attempts);
                    let ctrl_contract = PortableContract::new(
                        "cordis.portable",
                        "codec-v1",
                        "host.rctl",
                        "1.0.0",
                        [0u8; 32],
                    )
                    .expect("ctrl contract");
                    let ctrl_pub = provide_codec_service(
                        &host_ctx,
                        ServiceName::new("host.rctl"),
                        ctrl_contract,
                        CodecSet::single(CodecId::Json),
                        None,
                        move |_req: CodecRequest| {
                            let n = attempts_cb.fetch_add(1, Ordering::AcqRel);
                            Box::pin(async move {
                                let payload = if n == 0 {
                                    br#""F""#.to_vec()
                                } else {
                                    br#""O""#.to_vec()
                                };
                                Ok::<_, PortableServiceFailure>(CodecResponse {
                                    codec: CodecId::Json,
                                    payload,
                                })
                            })
                        },
                    )
                    .expect("provide host.rctl");

                    let wasm = build_hibernation_fault_component(2);
                    let def =
                        WasmComponentDefinition::from_bytes("hib.partial", "hib.partial", wasm)
                            .expect("component def")
                            .with_hibernatable(true)
                            .with_authority(standard_test_authority("hib.partial", &[]));
                    let handle = root
                        .spawn(executor.prepare_plugin(def).expect("prepare"))
                        .await
                        .expect("spawn partial-rehydrate guest");

                    let svc_contract = PortableContract::new(
                        "cordis.portable",
                        "codec-v1",
                        "wasm.hlog",
                        "1.0.0",
                        [0u8; 32],
                    )
                    .expect("wasm.hlog contract");
                    let bound = bind_codec_service(
                        &host_ctx,
                        &ServiceName::new("wasm.hlog"),
                        &svc_contract,
                        &CodecSet::single(CodecId::Json),
                    )
                    .expect("bind pre-hibernation wasm.hlog");
                    assert_eq!(
                        bound.call("ping", b"{}".to_vec()).await.unwrap(),
                        vec![0, 1]
                    );

                    assert_eq!(executor.hibernate_idle_plugins(Duration::ZERO).await, 1);
                    assert_eq!(executor.live_store_count(), 0);
                    assert_eq!(executor.hibernated_plugin_count(), 1);

                    // Wake attempt #1 traps at step 2 of `rehydrate()` after opening
                    // a stream + export. Only `RehydrateLog` entries may roll back;
                    // the pre-hibernation `wasm.hlog` service must survive intact
                    // and the slot must return to `Hibernated`.
                    let err = bound
                        .call("ping", b"{}".to_vec())
                        .await
                        .expect_err("step-2 rehydrate trap must fail first wake call");
                    assert!(
                        err.to_string().contains("trap") || err.to_string().contains("rehydrate"),
                        "case `{}`: unexpected wake failure `{err}`",
                        case.name
                    );
                    assert_eq!(executor.live_store_count(), 0);
                    assert_eq!(
                        executor.hibernated_plugin_count(),
                        1,
                        "failed rehydrate must restore HibernatedSlot count via RehydrateRestoreGuard"
                    );

                    // Wake attempt #2 succeeds (`host.rctl` returns `"O"`), proving
                    // pre-hibernation `wasm.hlog` publication was preserved!
                    assert_eq!(
                        bound
                            .call("ping", b"{}".to_vec())
                            .await
                            .expect("second wake succeeds"),
                        vec![1, 1]
                    );
                    assert_eq!(executor.live_store_count(), 1);
                    assert_eq!(executor.hibernated_plugin_count(), 0);

                    handle.dispose().await.expect("dispose partial guest");
                    ctrl_pub.remove().expect("remove host.rctl");
                    host_fiber.dispose().await.expect("dispose host bridge");
                }
                HibernationFaultKind::MultiErrorTeardownAggregatesAllFailures => {
                    let executor = WasmtimeExecutor::new().expect("executor");
                    let root = CoreContext::new();
                    let (host_fiber, host_ctx) =
                        super::capture_unbound_foreign_context(&root).await;

                    let wasm = build_hibernation_fault_component(3);
                    let def =
                        WasmComponentDefinition::from_bytes("hib.multifail", "hib.multifail", wasm)
                            .expect("component def")
                            .with_authority(standard_test_authority("hib.multifail", &[]));
                    let prepared_def = executor.prepare(def).expect("prepare def");
                    let mut inst = executor
                        .instantiate(prepared_def)
                        .await
                        .expect("instantiate");
                    inst.activate(host_ctx)
                        .await
                        .expect("activate on borrowed ForeignContext");

                    // Dispose the underlying fiber BEFORE closing `inst` so
                    // `publication.remove()` fails (`wasm.publication.remove`), while
                    // guest `dispose()` ALSO returns `guest/dispose-err`
                    // (`wasm.dispose.plugin_error`). Both failures must be retained.
                    host_fiber.dispose().await.expect("dispose backing fiber");
                    let err = inst
                        .close()
                        .await
                        .expect_err("multi-error teardown must return aggregated error");
                    let msg = err.to_string();
                    assert!(
                        msg.contains("wasm.publication.remove")
                            && msg.contains("wasm.dispose.plugin_error")
                            && msg.contains("guest/dispose-err"),
                        "case `{}`: expected both publication and guest dispose failures in `{msg}`",
                        case.name
                    );
                    assert_eq!(executor.live_store_count(), 0);
                }
            }
        }
    }
);

// ============================================================================
// Section 3: Negative & Fail-Closed `.cwasm` / Artifact Boundaries
// ============================================================================

#[cfg(unix)]
cordis_test!(
    timeout_ms = 60_000,
    async fn cwasm_nofollow_symlink_and_prepare_artifact_kind_fail_closed() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().expect("tempdir");
        let real_cache = dir.path().join("real-cache");
        std::fs::create_dir(&real_cache).unwrap();
        std::fs::set_permissions(&real_cache, std::fs::Permissions::from_mode(0o700)).unwrap();

        let symlink_cache = dir.path().join("symlink-cache");
        symlink(&real_cache, &symlink_cache).unwrap();
        assert!(
            WasmtimeExecutor::validate_cwasm_cache_dir(&symlink_cache).is_err(),
            "symlinked .cwasm cache directory must fail closed"
        );

        let wasm = build_stateful_wit_component("wasm.cwsm", true);
        let wasm_file = dir.path().join("guest.wasm");
        std::fs::write(&wasm_file, &wasm).unwrap();
        let symlink_wasm = dir.path().join("guest-link.wasm");
        symlink(&wasm_file, &symlink_wasm).unwrap();
        assert!(
            WasmComponentDefinition::from_file("cwasm.link", "cwasm.link", &symlink_wasm).is_err(),
            "WasmComponentDefinition::from_file must reject symlinked artifacts via NoFollow"
        );

        // First populate a real `.cwasm` file, then replace it with a symlink to
        // verify `SymlinkPolicy::NoFollow` increments `cwasm_cache_rejections`
        // (not `misses`) and falls back to fresh compilation.
        let seed_exec = WasmtimeExecutor::new()
            .unwrap()
            .with_cwasm_cache_dir(&real_cache);
        seed_exec
            .get_or_compile_component(Arc::from(wasm.as_slice()))
            .await
            .expect("seed .cwasm cache");
        assert_eq!(seed_exec.fresh_compile_count(), 1);

        let cwasm_entries: Vec<_> = std::fs::read_dir(&real_cache)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("cwasm"))
            .collect();
        assert_eq!(cwasm_entries.len(), 1);
        let cwasm_path = &cwasm_entries[0];
        let moved_target = dir.path().join("external.cwasm");
        std::fs::rename(cwasm_path, &moved_target).unwrap();
        symlink(&moved_target, cwasm_path).unwrap();

        let check_exec = WasmtimeExecutor::new()
            .unwrap()
            .with_cwasm_cache_dir(&real_cache);
        check_exec
            .get_or_compile_component(Arc::from(wasm.as_slice()))
            .await
            .expect("reject symlinked .cwasm and recompile safely");
        assert_eq!(
            check_exec.cwasm_cache_rejections(),
            1,
            "symlinked .cwasm entry must count as a rejection rather than a miss"
        );
        assert_eq!(check_exec.cwasm_cache_misses(), 0);
        assert_eq!(check_exec.fresh_compile_count(), 1);

        // Verify `detect_wasm_artifact_kind` distinguishes Component vs CoreModule.
        assert_eq!(
            cordis_backend_wasm::detect_wasm_artifact_kind(&wasm).unwrap(),
            WasmArtifactKind::Component
        );
        let bad_def = WasmComponentDefinition::from_bytes("bad.magic", "bad.magic", b"not-wasm");
        assert!(matches!(bad_def, Err(WasmLoadError::InvalidBinary(_))));
    }
);

// ============================================================================
// Section 4: 8-Way Concurrent `.cwasm` Single-Flight Compilation
// ============================================================================

cordis_test!(
    timeout_ms = 60_000,
    async fn eight_concurrent_component_compiles_deduplicate_to_single_cranelift_compile() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path().join("cwasm-singleflight");
        let executor = Arc::new(
            WasmtimeExecutor::new()
                .expect("create executor")
                .with_cwasm_cache_dir(&cache_dir),
        );
        let wasm: Arc<[u8]> = Arc::from(build_stateful_wit_component("wasm.sflt", true));
        let barrier = Arc::new(tokio::sync::Barrier::new(8));

        let mut joins = Vec::with_capacity(8);
        for _ in 0..8 {
            let exec = Arc::clone(&executor);
            let bytes = Arc::clone(&wasm);
            let gate = Arc::clone(&barrier);
            joins.push(tokio::spawn(async move {
                gate.wait().await;
                exec.get_or_compile_component(bytes)
                    .await
                    .expect("concurrent single-flight compile")
            }));
        }
        let mut compiled = Vec::with_capacity(8);
        for join in joins {
            compiled.push(join.await.expect("join concurrent compile"));
        }

        assert_eq!(
            executor.fresh_compile_count(),
            1,
            "8 concurrent cold compiles of identical Wasm bytes must execute Cranelift exactly once"
        );
        assert_eq!(executor.cached_component_count(), 1);
        drop(compiled);

        // A brand-new executor sharing `cache_dir` must hit the atomic `.cwasm` file
        // with zero fresh compiles.
        let cold_exec = WasmtimeExecutor::new()
            .expect("create cold executor")
            .with_cwasm_cache_dir(&cache_dir);
        cold_exec
            .get_or_compile_component(Arc::clone(&wasm))
            .await
            .expect("load from atomic .cwasm disk cache");
        assert_eq!(cold_exec.cwasm_cache_hits(), 1);
        assert_eq!(cold_exec.fresh_compile_count(), 0);
    }
);
