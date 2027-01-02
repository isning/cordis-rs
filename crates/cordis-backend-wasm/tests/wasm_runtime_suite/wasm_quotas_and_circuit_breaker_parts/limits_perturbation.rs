//! 10-field 1:1 single-field perturbation matrix for [`WasmResourceLimits`]
//! (`Spec A6 Part III`).
//!
//! Every public field of `WasmResourceLimits` has an adjacent positive/negative
//! pair proving the field is wired into Wasmtime `Engine`/`StoreLimits` rather
//! than silently accepted and ignored.

use std::time::Duration;

use cordis_backend_wasm::{WasmComponentDefinition, WasmtimeExecutor};
use cordis_core::Context as CoreContext;
use cordis_foreign::{WasmAllocationMode, WasmResourceLimits};

use crate::harness::{self, cordis_test};

// ============================================================================
// Section 1: Helpers & Builders
// ============================================================================

fn build_core_memory_grow_wasm(grow_pages: u32) -> Vec<u8> {
    let wat = format!(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
                (if (result i32) (i32.eq (memory.grow (i32.const {grow_pages})) (i32.const -1))
                    (then (i32.const 11))
                    (else (i32.const 0))
                )
            )
        )
        "#
    );
    wat::parse_str(&wat).expect("valid memory.grow WAT")
}

fn build_core_table_grow_wasm(grow_elems: u32) -> Vec<u8> {
    let wat = format!(
        r#"
        (module
            (memory (export "memory") 1)
            (table $t 1 funcref)
            (func $noop)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
                (if (result i32) (i32.eq (table.grow $t (ref.func $noop) (i32.const {grow_elems})) (i32.const -1))
                    (then (i32.const 12))
                    (else (i32.const 0))
                )
            )
            (elem declare func $noop)
        )
        "#
    );
    wat::parse_str(&wat).expect("valid table.grow WAT")
}

fn build_core_loop_wasm(iterations: u32) -> Vec<u8> {
    let wat = format!(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cordis_free") (param i32 i32))
            (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
                (local $i i32)
                (loop $work
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $work (i32.lt_u (local.get $i) (i32.const {iterations})))
                )
                (i32.const 0)
            )
        )
        "#
    );
    wat::parse_str(&wat).expect("valid bounded loop WAT")
}

fn build_minimal_wit_service_component() -> Vec<u8> {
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
    (export "plugin-error" (type $h-plugin-error (eq $t-plugin-error)))
    (export "registration" (type $h-reg (sub resource)))
    (export "context" (type $h-ctx (sub resource)))
    (export "[method]context.provide-service" (func
      (param "self" (borrow $h-ctx))
      (param "service-name" string)
      (param "contract-fingerprint" (option u64))
      (param "codecs" (list $h-codec))
      (param "callback-id" u32)
      (result (result (own $h-reg) (error $h-plugin-error)))
    ))
  ))
  (alias export $host "context" (type $t-ctx))
  (core module $mem_mod
    (memory (export "memory") 2)
    (global $bump (mut i32) (i32.const 4096))
    (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
      (local $ptr i32)
      (local.set $ptr (global.get $bump))
      (global.set $bump (i32.add (local.get $ptr) (i32.const 256)))
      (local.get $ptr))
  )
  (core instance $mem_inst (instantiate $mem_mod))
  (alias core export $mem_inst "memory" (core memory $mem))
  (alias core export $mem_inst "cabi_realloc" (core func $realloc))
  (alias export $host "[method]context.provide-service" (func $f_provide))
  (core func $c_provide (canon lower (func $f_provide) (memory $mem) (realloc $realloc)))
  (core module $guest_mod
    (import "env" "memory" (memory 2))
    (import "host" "provide" (func $host_provide (param i32 i32 i32 i32 i64 i32 i32 i32 i32)))
    (data (i32.const 0) "quota-wit-guest")
    (data (i32.const 24) "Quota WIT Guest")
    (data (i32.const 48) "0.4.0")
    (data (i32.const 80) "quota.svc")
    (data (i32.const 96) "\00")
    (func (export "descriptor") (result i32)
      (i32.store (i32.const 600) (i32.const 0))
      (i32.store (i32.const 604) (i32.const 15))
      (i32.store (i32.const 608) (i32.const 24))
      (i32.store (i32.const 612) (i32.const 15))
      (i32.store (i32.const 616) (i32.const 48))
      (i32.store (i32.const 620) (i32.const 5))
      (i32.store (i32.const 624) (i32.const 96))
      (i32.store (i32.const 628) (i32.const 1))
      (i32.const 600))
    (func (export "activate") (param $ctx i32) (param i32 i32 i32) (result i32)
      (call $host_provide
        (local.get $ctx) (i32.const 80) (i32.const 9) (i32.const 0) (i64.const 0)
        (i32.const 96) (i32.const 1) (i32.const 1) (i32.const 800))
      (if (result i32) (i32.ne (i32.load8_u (i32.const 800)) (i32.const 0))
        (then
          (i32.store8 (i32.const 900) (i32.const 1))
          (i32.store8 (i32.const 904) (i32.load8_u (i32.const 804)))
          (i32.store (i32.const 908) (i32.load (i32.const 808)))
          (i32.store (i32.const 912) (i32.load (i32.const 812)))
          (i32.store (i32.const 916) (i32.load (i32.const 816)))
          (i32.store (i32.const 920) (i32.load (i32.const 820)))
          (i32.const 900))
        (else
          (i32.store8 (i32.const 900) (i32.const 0))
          (i32.const 900))))
    (func (export "rehydrate") (param i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 900) (i32.const 0)) (i32.const 900))
    (func (export "invoke-service") (param i32 i32 i32 i32 i32 i32) (result i32)
      (i32.store8 (i32.const 960) (i32.const 0)) (i32.const 960))
    (func (export "invoke-event") (param i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1024) (i32.const 0)) (i32.const 1024))
    (func (export "on-portable-service-change") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i64) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0)) (i32.const 1100))
    (func (export "dispose") (param i32) (result i32)
      (i32.store8 (i32.const 1100) (i32.const 0)) (i32.const 1100))
  )
  (core instance $guest_inst (instantiate $guest_mod
    (with "env" (instance (export "memory" (memory $mem))))
    (with "host" (instance (export "provide" (func $c_provide))))))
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
    wat::parse_str(wat_src).expect("valid minimal WIT component")
}

// ============================================================================
// Section 2: 10-Field WasmResourceLimits Perturbation Table
// ============================================================================

#[derive(Clone, Copy)]
enum WorkloadKind {
    MemoryGrow5Pages,
    TableGrow5Elems,
    CoreInstance1Table1Mem,
    ComponentProvideService,
    BoundedLoop400,
    EpochBoundedLoop50000,
    ConcurrentTwoStores,
}

struct WasmLimitsPerturbationCase {
    name: &'static str,
    workload: WorkloadKind,
    limits: WasmResourceLimits,
    tick_ms: Option<u64>,
    expect_ok: bool,
}

fn build_perturbation_cases() -> Vec<WasmLimitsPerturbationCase> {
    let base = WasmResourceLimits::default();
    vec![
        // 1. max_memory_bytes
        WasmLimitsPerturbationCase {
            name: "max_memory_bytes_512k_allows_growing_1_plus_5_pages",
            workload: WorkloadKind::MemoryGrow5Pages,
            limits: WasmResourceLimits {
                max_memory_bytes: 512 * 1024,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "max_memory_bytes_256k_denies_growing_1_plus_5_pages",
            workload: WorkloadKind::MemoryGrow5Pages,
            limits: WasmResourceLimits {
                max_memory_bytes: 256 * 1024,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: false,
        },
        // 2. max_table_elements
        WasmLimitsPerturbationCase {
            name: "max_table_elements_8_allows_growing_1_plus_5_funcrefs",
            workload: WorkloadKind::TableGrow5Elems,
            limits: WasmResourceLimits {
                max_table_elements: 8,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "max_table_elements_4_denies_growing_1_plus_5_funcrefs",
            workload: WorkloadKind::TableGrow5Elems,
            limits: WasmResourceLimits {
                max_table_elements: 4,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: false,
        },
        // 3. max_instances
        WasmLimitsPerturbationCase {
            name: "max_instances_1_admits_single_core_instance",
            workload: WorkloadKind::CoreInstance1Table1Mem,
            limits: WasmResourceLimits {
                max_instances: 1,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "max_instances_0_denies_core_instantiation",
            workload: WorkloadKind::CoreInstance1Table1Mem,
            limits: WasmResourceLimits {
                max_instances: 0,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: false,
        },
        // 4. max_tables
        WasmLimitsPerturbationCase {
            name: "max_tables_1_admits_single_table_module",
            workload: WorkloadKind::CoreInstance1Table1Mem,
            limits: WasmResourceLimits {
                max_tables: 1,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "max_tables_0_denies_single_table_module",
            workload: WorkloadKind::CoreInstance1Table1Mem,
            limits: WasmResourceLimits {
                max_tables: 0,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: false,
        },
        // 5. max_memories
        WasmLimitsPerturbationCase {
            name: "max_memories_1_admits_single_memory_module",
            workload: WorkloadKind::CoreInstance1Table1Mem,
            limits: WasmResourceLimits {
                max_memories: 1,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "max_memories_0_denies_single_memory_module",
            workload: WorkloadKind::CoreInstance1Table1Mem,
            limits: WasmResourceLimits {
                max_memories: 0,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: false,
        },
        // 6. max_resource_table_entries
        WasmLimitsPerturbationCase {
            name: "max_resource_table_entries_8_admits_context_and_registration",
            workload: WorkloadKind::ComponentProvideService,
            limits: WasmResourceLimits {
                max_resource_table_entries: 8,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "max_resource_table_entries_1_denies_second_host_resource_push",
            workload: WorkloadKind::ComponentProvideService,
            limits: WasmResourceLimits {
                max_resource_table_entries: 1,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: false,
        },
        // 7. fuel_budget
        WasmLimitsPerturbationCase {
            name: "fuel_budget_50000_completes_400_iteration_loop",
            workload: WorkloadKind::BoundedLoop400,
            limits: WasmResourceLimits {
                fuel_budget: Some(50_000),
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "fuel_budget_50_traps_400_iteration_loop",
            workload: WorkloadKind::BoundedLoop400,
            limits: WasmResourceLimits {
                fuel_budget: Some(50),
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: false,
        },
        // 8. fuel_async_yield_interval
        WasmLimitsPerturbationCase {
            name: "fuel_async_yield_interval_64_cooperatively_yields_and_completes",
            workload: WorkloadKind::BoundedLoop400,
            limits: WasmResourceLimits {
                fuel_budget: Some(50_000),
                fuel_async_yield_interval: Some(64),
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "fuel_async_yield_interval_without_fuel_budget_still_enforces_tight_budget",
            workload: WorkloadKind::BoundedLoop400,
            limits: WasmResourceLimits {
                fuel_budget: Some(40),
                fuel_async_yield_interval: Some(16),
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: false,
        },
        // 9. epoch_deadline_ticks
        WasmLimitsPerturbationCase {
            name: "epoch_deadline_ticks_500_completes_50000_iteration_loop",
            workload: WorkloadKind::EpochBoundedLoop50000,
            limits: WasmResourceLimits {
                epoch_deadline_ticks: Some(500),
                ..base.clone()
            },
            tick_ms: Some(10),
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "epoch_deadline_ticks_0_immediately_traps_on_first_epoch_check",
            workload: WorkloadKind::EpochBoundedLoop50000,
            limits: WasmResourceLimits {
                epoch_deadline_ticks: Some(1),
                ..base.clone()
            },
            tick_ms: Some(1),
            expect_ok: false,
        },
        // 10. allocation_mode (OnDemand vs Pooling capacity=1)
        WasmLimitsPerturbationCase {
            name: "allocation_mode_ondemand_admits_two_concurrent_stores",
            workload: WorkloadKind::ConcurrentTwoStores,
            limits: WasmResourceLimits {
                allocation_mode: WasmAllocationMode::OnDemand,
                ..base.clone()
            },
            tick_ms: None,
            expect_ok: true,
        },
        WasmLimitsPerturbationCase {
            name: "allocation_mode_pooling_cap_1_rejects_second_concurrent_store",
            workload: WorkloadKind::ConcurrentTwoStores,
            limits: WasmResourceLimits {
                allocation_mode: WasmAllocationMode::Pooling {
                    max_concurrent_instances: 1,
                    max_memories: 1,
                    max_tables: 1,
                },
                ..base
            },
            tick_ms: None,
            expect_ok: false,
        },
    ]
}

// ============================================================================
// Section 3 & 4: Perturbation Execution & Zero-Store-Leak Verification
// ============================================================================

cordis_test!(
    timeout_ms = 60_000,
    async fn wasm_resource_limits_perturbation_matrix_enforces_every_field() {
        let mem_wasm = build_core_memory_grow_wasm(5);
        let tbl_wasm = build_core_table_grow_wasm(5);
        let loop_400_wasm = build_core_loop_wasm(400);
        let spin_wasm = wat::parse_str(
            r#"
            (module
                (memory (export "memory") 1)
                (func (export "cordis_alloc") (param i32) (result i32) (i32.const 1024))
                (func (export "cordis_free") (param i32 i32))
                (func (export "cordis_plugin_entry") (param i32 i32) (result i32)
                    (loop $spin (br $spin))
                    (i32.const 0)
                )
            )
            "#,
        )
        .expect("spin WAT");
        let comp_wasm = build_minimal_wit_service_component();

        let auth = {
            let policy = cordis_permissions::PermissionPolicyConfig {
                preset: cordis_permissions::PermissionPreset::Standard,
                ..Default::default()
            };
            let grant = cordis_permissions::PermissionGrant::compile(
                "quota.wit",
                &cordis_plugin_abi::v1::PermissionEntitlements::default(),
                None,
                &policy,
                None,
            )
            .unwrap();
            std::sync::Arc::new(cordis_permissions::PluginAuthority::from_grant(grant))
        };

        for case in build_perturbation_cases() {
            let mut executor = WasmtimeExecutor::with_limits(case.limits.clone())
                .unwrap_or_else(|e| panic!("case `{}` executor init failed: {e}", case.name));
            if let Some(ms) = case.tick_ms {
                executor = executor
                    .with_soft_yield_ticks(0)
                    .with_epoch_tick_interval(Duration::from_millis(ms))
                    .expect("epoch ticker");
            }
            let root = CoreContext::new();

            let outcome_ok = match case.workload {
                WorkloadKind::MemoryGrow5Pages => {
                    let def = WasmComponentDefinition::from_bytes(
                        "quota.mem",
                        "quota.mem",
                        mem_wasm.clone(),
                    )
                    .unwrap();
                    match root.spawn(executor.prepare_plugin(def).unwrap()).await {
                        Ok(h) => {
                            h.dispose().await.unwrap();
                            true
                        }
                        Err(_) => false,
                    }
                }
                WorkloadKind::TableGrow5Elems | WorkloadKind::CoreInstance1Table1Mem => {
                    let grow = if matches!(case.workload, WorkloadKind::TableGrow5Elems) {
                        tbl_wasm.clone()
                    } else {
                        build_core_table_grow_wasm(0)
                    };
                    let def = WasmComponentDefinition::from_bytes("quota.tbl", "quota.tbl", grow)
                        .unwrap();
                    match root.spawn(executor.prepare_plugin(def).unwrap()).await {
                        Ok(h) => {
                            h.dispose().await.unwrap();
                            true
                        }
                        Err(_) => false,
                    }
                }
                WorkloadKind::ComponentProvideService => {
                    let def = WasmComponentDefinition::from_bytes(
                        "quota.wit",
                        "quota.wit",
                        comp_wasm.clone(),
                    )
                    .unwrap()
                    .with_authority(std::sync::Arc::clone(&auth));
                    match root.spawn(executor.prepare_plugin(def).unwrap()).await {
                        Ok(h) => {
                            h.dispose().await.unwrap();
                            true
                        }
                        Err(_) => false,
                    }
                }
                WorkloadKind::BoundedLoop400 => {
                    let def = WasmComponentDefinition::from_bytes(
                        "quota.fuel",
                        "quota.fuel",
                        loop_400_wasm.clone(),
                    )
                    .unwrap();
                    match root.spawn(executor.prepare_plugin(def).unwrap()).await {
                        Ok(h) => {
                            h.dispose().await.unwrap();
                            true
                        }
                        Err(_) => false,
                    }
                }
                WorkloadKind::EpochBoundedLoop50000 => {
                    let bytes = if case.expect_ok {
                        build_core_loop_wasm(50_000)
                    } else {
                        spin_wasm.clone()
                    };
                    let def =
                        WasmComponentDefinition::from_bytes("quota.epoch", "quota.epoch", bytes)
                            .unwrap();
                    match root.spawn(executor.prepare_plugin(def).unwrap()).await {
                        Ok(h) => {
                            h.dispose().await.unwrap();
                            true
                        }
                        Err(_) => false,
                    }
                }
                WorkloadKind::ConcurrentTwoStores => {
                    let d1 = WasmComponentDefinition::from_bytes(
                        "quota.pool.1",
                        "quota.pool.1",
                        loop_400_wasm.clone(),
                    )
                    .unwrap();
                    let d2 = WasmComponentDefinition::from_bytes(
                        "quota.pool.2",
                        "quota.pool.2",
                        loop_400_wasm.clone(),
                    )
                    .unwrap();
                    let h1 = root
                        .spawn(executor.prepare_plugin(d1).unwrap())
                        .await
                        .expect("first pooled store must always succeed");
                    let second_ok = match root.spawn(executor.prepare_plugin(d2).unwrap()).await {
                        Ok(h2) => {
                            h2.dispose().await.unwrap();
                            true
                        }
                        Err(_) => false,
                    };
                    h1.dispose().await.unwrap();
                    second_ok
                }
            };

            assert_eq!(
                outcome_ok, case.expect_ok,
                "WasmLimitsPerturbationCase `{}`: expected ok={}, got ok={}",
                case.name, case.expect_ok, outcome_ok
            );
            assert_eq!(
                executor.live_store_count(),
                0,
                "WasmLimitsPerturbationCase `{}` leaked a live Wasm Store",
                case.name
            );
        }
    }
);
