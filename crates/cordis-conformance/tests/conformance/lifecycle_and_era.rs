//! Layer-3 conformance suite: Fiber lifecycle transitions, restart/update,
//! `RaceBarrier` concurrent close drain, and >4 KiB / double-Drop panic containment.

use super::conformance_driver::BackendConformanceDriver;

pub async fn run_lifecycle_and_era_suite<D: BackendConformanceDriver>(driver: &D) {
    driver.verify_lifecycle_transitions_and_restart().await;
    driver
        .verify_concurrent_close_at_race_barrier_prevents_late_publication()
        .await;
    driver.verify_panic_and_trap_containment().await;
}
