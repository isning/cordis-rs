//! Mid-call `close()` race barrier invariant tests for Core Wasm modules:
//! parking `cordis_service_dispatch` inside a host call while a concurrent
//! `close()` drains `core_live_slot` and `core_retained` must never leak a
//! late provider publication onto the host runtime.

use std::sync::Arc;

use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::Context;
use cordis_core::service::{PortableContract, ServiceName};
use cordis_foreign::{
    CodecId, CodecRequest, CodecResponse, CodecSet, bind_codec_service, provide_codec_service,
};

use super::harness::{self, RaceBarrier, cordis_test};
use super::{prepare_host_bridge, standard_test_authority};
use parking_lot::Mutex;

fn build_mid_call_close_core_wasm_module() -> Vec<u8> {
    let provide_entry = r#"{"service":"corewasm.midcall","codecs":["json"]}"#;
    let call_barrier = r#"{"service":"host.barrier.svc","method":"park","payload":{}}"#;
    let provide_late = r#"{"service":"corewasm.late.leak","codecs":["json"]}"#;

    let wat = format!(
        r#"
(module
  (import "cordis" "cordis_host_call"
    (func $host_call (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 4096))
  (data (i32.const 1024) "{provide_entry_escaped}")
  (data (i32.const 1152) "{call_barrier_escaped}")
  (data (i32.const 1280) "{provide_late_escaped}")
  (data (i32.const 1408) "{{\"done\":true}}")

  (func $alloc (export "cordis_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 16))))
    (local.get $ptr))

  (func (export "cordis_free") (param $ptr i32) (param $len i32)
    nop)

  (func (export "cordis_plugin_entry") (param $cfg_ptr i32) (param $cfg_len i32) (result i32)
    (call $host_call
      (i32.const 1)
      (i32.const 1024)
      (i32.const {provide_entry_len})
      (i32.const 512)
      (i32.const 516)))

  (func (export "cordis_service_dispatch")
    (param $svc_ptr i32) (param $svc_len i32) (param $codec i32)
    (param $req_ptr i32) (param $req_len i32)
    (param $out_ptr_ptr i32) (param $out_len_ptr i32)
    (result i32)
    (local $dst i32)
    ;; 1. Park inside host service `host.barrier.svc`
    (drop (call $host_call
      (i32.const 2)
      (i32.const 1152)
      (i32.const {call_barrier_len})
      (i32.const 520)
      (i32.const 524)))
    ;; 2. After concurrent close() is initiated and barrier releases, attempt a late publication
    (drop (call $host_call
      (i32.const 1)
      (i32.const 1280)
      (i32.const {provide_late_len})
      (i32.const 528)
      (i32.const 532)))
    (local.set $dst (call $alloc (i32.const 13)))
    (memory.copy (local.get $dst) (i32.const 1408) (i32.const 13))
    (i32.store (local.get $out_ptr_ptr) (local.get $dst))
    (i32.store (local.get $out_len_ptr) (i32.const 13))
    (i32.const 0))
)
"#,
        provide_entry_escaped = provide_entry.replace('"', "\\\""),
        provide_entry_len = provide_entry.len(),
        call_barrier_escaped = call_barrier.replace('"', "\\\""),
        call_barrier_len = call_barrier.len(),
        provide_late_escaped = provide_late.replace('"', "\\\""),
        provide_late_len = provide_late.len(),
    );
    wat::parse_str(&wat).expect("parse mid-call close Core Wasm WAT")
}

cordis_test!(
    timeout_ms = 30_000,
    async fn core_wasm_concurrent_close_at_mid_call_barrier_takes_slot_with_zero_late_publication()
    {
        let root = Context::new();
        let captured_host = Arc::new(Mutex::new(None));
        let host_fiber = root
            .spawn(prepare_host_bridge(Arc::clone(&captured_host)))
            .await
            .expect("spawn host bridge");
        let host_ctx = captured_host
            .lock()
            .take()
            .expect("captured host ForeignContext");

        let barrier = RaceBarrier::new("core_wasm_mid_call_close_barrier");
        let barrier_in_svc = barrier.clone();
        let barrier_contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            "host.barrier.svc",
            "1.0.0",
            [0u8; 32],
        )
        .expect("barrier contract");
        let host_pub = provide_codec_service(
            &host_ctx,
            ServiceName::from("host.barrier.svc"),
            barrier_contract,
            CodecSet::new([CodecId::Json]),
            None,
            move |req: CodecRequest| {
                let barrier_in_svc = barrier_in_svc.clone();
                Box::pin(async move {
                    barrier_in_svc.arrive_and_wait().await;
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: b"{}".to_vec(),
                    })
                })
            },
        )
        .expect("publish host.barrier.svc");

        let executor = WasmtimeExecutor::new().expect("create executor");
        let wasm_bytes = build_mid_call_close_core_wasm_module();
        let def = WasmComponentDefinition::from_bytes(
            "corewasm.midcall.plugin",
            "corewasm.midcall.plugin",
            wasm_bytes,
        )
        .expect("valid core wasm def")
        .with_authority(standard_test_authority("corewasm.midcall.plugin", &[]));
        let wasm_fiber = root
            .spawn(executor.prepare_plugin(def).expect("prepare core wasm"))
            .await
            .expect("activate core wasm");
        assert_eq!(executor.live_store_count(), 1);

        let midcall_contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            "corewasm.midcall",
            "1.0.0",
            [0u8; 32],
        )
        .expect("midcall contract");
        let bound = bind_codec_service(
            &host_ctx,
            &ServiceName::new("corewasm.midcall"),
            &midcall_contract,
            &CodecSet::new([CodecId::Json]),
        )
        .expect("bind corewasm.midcall");

        let call_task = tokio::spawn(async move { bound.call("go", b"{}".to_vec()).await });

        // Wait until `cordis_service_dispatch` is deterministically parked inside `host.barrier.svc`.
        barrier.wait_arrived().await;

        // Concurrently initiate fiber disposal (`WasmComponentInstance::close()`) before releasing the barrier.
        let dispose_task = tokio::spawn(async move { wasm_fiber.dispose().await });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        // Release the parked mid-call host barrier and await both tasks.
        barrier.release();
        let _call_outcome = call_task.await.expect("join mid-call task");
        dispose_task
            .await
            .expect("join dispose task")
            .expect("dispose succeeds cleanly");

        assert_eq!(
            executor.live_store_count(),
            0,
            "core_live_slot must be taken and Store dropped with zero leaks"
        );
        let active_services: Vec<String> = root
            .runtime_snapshot()
            .services()
            .iter()
            .map(|s| s.service().to_owned())
            .collect();
        assert!(
            !active_services.iter().any(|s| s == "corewasm.late.leak"),
            "late OP_PROVIDE_SERVICE during concurrent close() must never leak onto runtime: {active_services:?}"
        );
        assert!(
            !active_services.iter().any(|s| s == "corewasm.midcall"),
            "initial Core Wasm publication must be withdrawn after close(): {active_services:?}"
        );

        let _ = host_pub.remove();
        host_fiber.dispose().await.expect("dispose host fiber");
    }
);
