//! 500-cycle hot-reload & Wasm hibernation/rehydration flat-RSS churn gate.
//!
//! Exercises 500 full cycles of:
//! - Static Rust fiber `.restart().await`, service RPC, and parallel event dispatch
//! - Native C-ABI hot-reload spawn/dispose rotation against a shared `LoadedCAbiLibrary`
//! - Hibernatable Wasm Component on-demand RPC rehydration followed by immediate
//!   `hibernate_idle_plugins(Duration::ZERO)` eviction
//!
//! Verifies post-churn `VmRSS < 100 MiB` and bounded flat-RSS delta (`< 16 MiB`
//! above post-warmup baseline across 500 cycles) with zero leaked Wasm stores or
//! C-ABI instances.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cordis_backend_native::{
    CAbiDefinition, CAbiExecutor, NativeUnloadPolicy, StagePolicy, install_native_bridge,
};
use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::event::Routing;
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context as CoreContext, FiberState, Plugin, PreparedPlugin};
use cordis_foreign::{CodecId, CodecSet, ForeignPlugin, WasmResourceLimits, bind_codec_service};
use parking_lot::Mutex;

use crate::harness::{self, cordis_test};
use crate::{
    CaptureContextDef, GateTickEvent, HostBridgeExecutor, RSS_BUDGET_KIB, StaticEchoService,
    StaticGatePlugin, build_dedup_wit_component, c_abi_so_path, standard_gate_authority,
};

const WARMUP_CYCLES: usize = 25;
const CHURN_CYCLES: usize = 500;
#[cfg(target_os = "linux")]
const MAX_FLAT_RSS_DELTA_KIB: u64 = 16 * 1024; // 16 MiB ceiling across 500 full cycles

cordis_test! {
    timeout_ms = 180_000,
    async fn five_hundred_cycle_hot_reload_and_hibernation_churn_maintains_flat_rss() {
        let root = CoreContext::new();
        let _bridge = install_native_bridge(&root).expect("install native bridge");

        let bridge_slot = Arc::new(Mutex::new(None));
        let bridge_plugin = ForeignPlugin::new("churn-host-bridge", Arc::new(HostBridgeExecutor));
        let bridge_input = bridge_plugin
            .prepare(CaptureContextDef(Arc::clone(&bridge_slot)))
            .unwrap();
        let bridge_fiber = root
            .spawn(PreparedPlugin::from_input(bridge_plugin, bridge_input))
            .await
            .expect("spawn churn host bridge");
        let foreign_ctx = bridge_slot.lock().take().expect("captured ForeignContext");

        let static_service_hits = Arc::new(AtomicUsize::new(0));
        let static_event_hits = Arc::new(AtomicUsize::new(0));
        let static_plugin = StaticGatePlugin {
            idx: 0,
            provide_root_service: true,
            service_hits: Arc::clone(&static_service_hits),
            event_hits: Arc::clone(&static_event_hits),
        };
        let static_fiber = root
            .spawn(PreparedPlugin::from_input(static_plugin, ()))
            .await
            .expect("spawn churn static plugin");
        assert_eq!(static_fiber.ready().await.unwrap(), FiberState::Active);

        let wasm_limits = WasmResourceLimits {
            max_memory_bytes: 256 * 1024,
            max_table_elements: 256,
            max_instances: 4,
            max_tables: 4,
            max_memories: 2,
            max_resource_table_entries: 1024,
            fuel_budget: None,
            fuel_async_yield_interval: None,
            epoch_deadline_ticks: Some(200),
            allocation_mode: Default::default(),
        };
        let wasm_exec =
            Arc::new(WasmtimeExecutor::with_limits(wasm_limits).expect("create WasmtimeExecutor"));
        let shared_wasm_bytes = build_dedup_wit_component();
        let wasm_def = WasmComponentDefinition::from_bytes(
            "churn.wasm.hib",
            "churn.wasm.hib",
            shared_wasm_bytes,
        )
        .expect("create hibernatable Wasm definition")
        .with_authority(standard_gate_authority("churn.wasm.hib"))
        .with_hibernatable(true)
        .with_config(CodecId::Json, b"wasm.churn".to_vec());
        let wasm_fiber = root
            .spawn(wasm_exec.prepare_plugin(wasm_def).expect("prepare churn Wasm"))
            .await
            .expect("spawn churn Wasm");
        assert_eq!(wasm_fiber.ready().await.unwrap(), FiberState::Active);

        let wasm_contract =
            PortableContract::new("cordis.portable", "codec-v1", "wasm.churn", "1.0.0", [0u8; 32])
                .expect("valid Wasm PortableContract");
        let wasm_svc_name = ServiceName::from("wasm.churn");

        let c_abi_exec = Arc::new(CAbiExecutor::new());
        let shared_c_abi_lib = CAbiExecutor::load_library(
            c_abi_so_path(),
            StagePolicy::StageCopy,
            NativeUnloadPolicy::RetainMapping,
            None,
        )
        .expect("load shared C-ABI fixture");

        let run_one_cycle = |cycle: usize| {
            let root = root.clone();
            let static_fiber = static_fiber.clone();
            let wasm_exec = Arc::clone(&wasm_exec);
            let foreign_ctx = foreign_ctx.clone();
            let wasm_contract = wasm_contract.clone();
            let wasm_svc_name = wasm_svc_name.clone();
            let c_abi_exec = Arc::clone(&c_abi_exec);
            let shared_c_abi_lib = Arc::clone(&shared_c_abi_lib);
            async move {
                // 1. Static fiber restart + service call + event dispatch.
                static_fiber.restart().await.expect("restart static fiber");
                let svc = root
                    .try_service::<StaticEchoService>()
                    .expect("static service republished after restart");
                assert_eq!(svc.ping(cycle), cycle);
                root.emit_parallel::<GateTickEvent>(Routing::Unscoped, cycle)
                    .await
                    .expect("emit GateTickEvent");

                // 2. Hibernatable Wasm rehydration RPC + immediate idle hibernation.
                let bound = bind_codec_service(
                    &foreign_ctx,
                    &wasm_svc_name,
                    &wasm_contract,
                    &CodecSet::new([CodecId::Json]),
                )
                .expect("bind hibernatable Wasm service");
                let reply = bound.call("ping", b"{}".to_vec()).await.expect("rehydrate Wasm RPC");
                assert_eq!(reply, vec![1u8]);
                let evicted = wasm_exec.hibernate_idle_plugins(Duration::ZERO).await;
                assert_eq!(evicted, 1, "hibernatable Wasm instance must evict store cleanly");

                // 3. C-ABI hot-reload spawn + active check + clean dispose.
                let def = CAbiDefinition::from_loaded("churn.cabi", shared_c_abi_lib)
                    .with_authority(standard_gate_authority("churn.cabi"))
                    .with_config_bytes(b"{}".to_vec());
                let cabi_fiber = root
                    .spawn(c_abi_exec.prepare_plugin(def).expect("prepare churn C-ABI"))
                    .await
                    .expect("spawn churn C-ABI");
                assert_eq!(cabi_fiber.ready().await.unwrap(), FiberState::Active);
                cabi_fiber.dispose().await.expect("dispose churn C-ABI");
            }
        };

        for cycle in 0..WARMUP_CYCLES {
            run_one_cycle(cycle).await;
        }

        #[cfg(target_os = "linux")]
        let warmup_rss_kib = crate::read_proc_self_vm_rss_kib();

        for cycle in 0..CHURN_CYCLES {
            run_one_cycle(WARMUP_CYCLES + cycle).await;
        }

        let total_cycles = WARMUP_CYCLES + CHURN_CYCLES;
        assert_eq!(static_service_hits.load(Ordering::Relaxed), total_cycles);
        assert_eq!(static_event_hits.load(Ordering::Relaxed), total_cycles);
        assert_eq!(wasm_exec.hibernated_plugin_count(), 1);
        assert_eq!(wasm_exec.live_store_count(), 0);
        assert_eq!(c_abi_exec.live_instance_count(), 0);

        #[cfg(target_os = "linux")]
        {
            let post_rss_kib = crate::read_proc_self_vm_rss_kib();
            let delta_kib = post_rss_kib.saturating_sub(warmup_rss_kib);
            println!(
                "[500-Cycle Churn Flat-RSS Gate] cycles={} | warmup_VmRSS={} KiB ({:.2} MiB) | post_VmRSS={} KiB ({:.2} MiB) | delta={} KiB ({:.2} MiB)",
                CHURN_CYCLES,
                warmup_rss_kib,
                warmup_rss_kib as f64 / 1024.0,
                post_rss_kib,
                post_rss_kib as f64 / 1024.0,
                delta_kib,
                delta_kib as f64 / 1024.0,
            );
            assert!(
                post_rss_kib < RSS_BUDGET_KIB,
                "post-churn VmRSS {post_rss_kib} KiB exceeded 100 MiB ({RSS_BUDGET_KIB} KiB) budget"
            );
            assert!(
                delta_kib < MAX_FLAT_RSS_DELTA_KIB,
                "500-cycle churn VmRSS grew by {delta_kib} KiB (>= {MAX_FLAT_RSS_DELTA_KIB} KiB flat-RSS ceiling)"
            );
        }

        wasm_fiber.dispose().await.expect("dispose churn Wasm");
        static_fiber.dispose().await.expect("dispose churn static");
        bridge_fiber.dispose().await.expect("dispose churn host bridge");
        assert_eq!(wasm_exec.hibernated_plugin_count(), 0);
    }
}
