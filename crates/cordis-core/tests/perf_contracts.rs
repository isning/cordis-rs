//! Heap-allocation and asymptotic scaling contracts (`N = 64` vs `N = 1024`)
//! for `cordis-core` hot paths and `O(log N)` lifecycle/capability containers.

#[path = "../../../tests/support/harness.rs"]
mod harness;

use cordis_core::__internal::{
    PortableCallEnvelope, PortableCapabilityEndpoint, PortableExecutionDomain,
    capture_foreign_context,
};
use cordis_core::event::{ListenerOptions, mapper_sync};
use cordis_core::service::{PortableContract, PortableValueNode, ServiceName, ValuePacket};
use cordis_core::{Context, Plugin, PreparedPlugin};
use harness::{CountingAlloc, SplitMix64, cordis_test};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;

// ============================================================================
// 1. Runner & Rig
// ============================================================================

struct NoopConfigPlugin;

impl Plugin for NoopConfigPlugin {
    type Config = u64;
    type Input = u64;
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, cfg: u64) -> Result<u64, Infallible> {
        Ok(cfg)
    }

    async fn apply(&self, _ctx: Context, _input: &u64) -> Result<(), Infallible> {
        Ok(())
    }
}

fn contract(name: &str, tag: u8) -> PortableContract {
    PortableContract::new("cordis.perf", "contract", name, "1.0.0", [tag; 32]).unwrap()
}

fn median_nanos(mut samples: [u128; 5]) -> u128 {
    samples.sort_unstable();
    samples[2].max(1)
}

#[test]
fn hot_path_zero_and_single_allocation_contracts_hold() {
    run_allocation_contract_table();
}

cordis_test! {
    async fn capability_staging_and_inline_dedup_allocation_contracts_hold() {
        run_capability_allocation_contracts().await;
    }
}

cordis_test! {
    timeout_ms = 30_000,
    async fn container_scaling_ratios_n64_vs_n1024_stay_subquadratic() {
        run_asymptotic_scaling_contracts().await;
    }
}

// ============================================================================
// 2. Positive & Single-Field Perturbation Allocation Contract Table
// ============================================================================

struct HotPathAllocCase {
    name: &'static str,
    expected_allocs: usize,
    run: fn(),
}

fn alloc_service_name_from_str() {
    let name = ServiceName::new("cordis.perf.single_arc_str");
    std::hint::black_box(name);
}

fn alloc_zero_observer_logger_emit() {
    // Warm thread-local / root outside measurement in caller; measure steady-state 0-exporter log.
    thread_local! {
        static WARM_CTX: Context = Context::new();
    }
    WARM_CTX.with(|ctx| {
        let logger = ctx.logger();
        let stats = CountingAlloc::measure(|| {
            logger.info("steady-state zero-exporter probe");
        });
        assert_eq!(
            stats.count, 0,
            "0-exporter logger emit must allocate 0 snapshots"
        );
    });
}

const HOT_PATH_ALLOC_CASES: &[HotPathAllocCase] = &[HotPathAllocCase {
    name: "service_name_new_from_borrowed_str_allocates_once",
    expected_allocs: 1,
    run: alloc_service_name_from_str,
}];

fn run_allocation_contract_table() {
    let mut failures = Vec::new();
    for case in HOT_PATH_ALLOC_CASES {
        let stats = CountingAlloc::measure(case.run);
        if stats.count != case.expected_allocs {
            failures.push(format!(
                "case `{}`: expected {} allocs, observed {:?}",
                case.name, case.expected_allocs, stats
            ));
        }
    }
    alloc_zero_observer_logger_emit();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ============================================================================
// 3. Boundary & Zero-Alloc Capability Staging / ExactSizeIterator Contracts
// ============================================================================

async fn run_capability_allocation_contracts() {
    let root = Context::new();
    let foreign = capture_foreign_context(&root).expect("capture root foreign capability");
    foreign
        .bind_portable_execution_domain(PortableExecutionDomain::reentrant())
        .expect("bind domain");

    let endpoint: Arc<dyn PortableCapabilityEndpoint> = Arc::new(|req| async move { Ok(req) });
    let mut caps = Vec::with_capacity(8);
    for idx in 0..8_u8 {
        caps.push(
            foreign
                .issue_portable_capability(contract("inline-cap", idx + 1), endpoint.clone())
                .expect("issue capability"),
        );
    }

    // 1. `stage_call_transfer` + `rollback` performs 0 heap allocations.
    let single = caps.pop().unwrap();
    let recovered = CountingAlloc::assert_zero_allocs("stage_call_transfer_and_rollback", || {
        let staged = single.stage_call_transfer();
        let (_, owner) = staged.rollback();
        owner
    });
    caps.push(recovered);

    // 2. Constructing a `PortableCallEnvelope` and iterating `ExactSizeIterator`
    //    `transfer_contracts()` / `borrow_contracts()` allocates 0 heap blocks.
    let mut env = PortableCallEnvelope::new(ValuePacket {
        root: 0,
        nodes: vec![PortableValueNode::Unit],
    });
    for c in &caps {
        env = env
            .attach_borrow(c.stage_borrow())
            .ok()
            .expect("attach 8 inline borrows");
    }
    CountingAlloc::assert_zero_allocs("exact_size_contract_iterators", || {
        assert_eq!(env.borrow_contracts().len(), 8);
        assert_eq!(env.transfer_contracts().len(), 0);
        let count = env.borrow_contracts().count();
        assert_eq!(count, 8);
    });
    drop(env);

    for c in caps {
        c.release().await.expect("release capability");
    }
}

// ============================================================================
// 4. Asymptotic Container Scaling Probes (`N = 64` vs `N = 1024`)
// ============================================================================

async fn measure_update_store_middle_removals(n: usize) -> u128 {
    let mut trials = [0_u128; 5];
    for slot in &mut trials {
        let root = Context::new();
        let mut regs = Vec::with_capacity(n);
        for _ in 0..n {
            regs.push(
                root.on_update::<NoopConfigPlugin, _>(
                    mapper_sync(|_ctx, v| Ok::<_, Infallible>(v + 1)),
                    ListenerOptions::default(),
                )
                .unwrap(),
            );
        }
        let mut order: Vec<usize> = (0..n).collect();
        let mut rng = SplitMix64::new(0xA510_1024_0000 + n as u64);
        rng.shuffle(&mut order);
        let mut by_idx: Vec<Option<_>> = regs.into_iter().map(Some).collect();

        let t0 = Instant::now();
        for idx in order {
            let reg = by_idx[idx].take().unwrap();
            assert!(reg.remove());
        }
        *slot = t0.elapsed().as_nanos();
    }
    median_nanos(trials)
}

async fn measure_plugin_group_random_disposals(n: usize) -> u128 {
    let mut trials = [0_u128; 3];
    for slot in &mut trials {
        let root = Context::new();
        let mut handles = Vec::with_capacity(n);
        for i in 0..n {
            handles.push(
                root.spawn(PreparedPlugin::from_input(NoopConfigPlugin, i as u64))
                    .await
                    .unwrap(),
            );
        }
        let mut rng = SplitMix64::new(0xB620_1024_0000 + n as u64);
        rng.shuffle(&mut handles);

        let t0 = Instant::now();
        for h in handles {
            h.dispose().await.unwrap();
        }
        *slot = t0.elapsed().as_nanos();
    }
    trials.sort_unstable();
    trials[1].max(1)
}

async fn run_asymptotic_scaling_contracts() {
    // Warm paths before timing.
    let _ = measure_update_store_middle_removals(16).await;
    let _ = measure_plugin_group_random_disposals(16).await;

    // 16x input growth (`64 -> 1024`):
    // - True O(N log N) grows by ~16 * (10 / 6) ≈ 26.7x.
    // - An O(N^2) regression grows by 16^2 = 256x.
    // Cap at <= 120x so scheduler noise never flakes while O(N^2) regressions fail closed.
    let u64_ns = measure_update_store_middle_removals(64).await;
    let u1024_ns = measure_update_store_middle_removals(1024).await;
    let update_ratio = (u1024_ns as f64) / (u64_ns as f64);
    assert!(
        update_ratio <= 120.0,
        "UpdateStore middle removal regressed toward O(N^2): N=64 took {u64_ns}ns, N=1024 took {u1024_ns}ns (ratio={update_ratio:.1}x)"
    );

    let g64_ns = measure_plugin_group_random_disposals(64).await;
    let g1024_ns = measure_plugin_group_random_disposals(1024).await;
    let group_ratio = (g1024_ns as f64) / (g64_ns as f64);
    assert!(
        group_ratio <= 120.0,
        "PluginGroup random disposal regressed toward O(N^2): N=64 took {g64_ns}ns, N=1024 took {g1024_ns}ns (ratio={group_ratio:.1}x)"
    );
}
