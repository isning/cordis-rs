//! Layer-3 conformance suite: initial `credit = 4` 256-frame canary backpressure
//! pipeline, `MAX_STREAM_CREDIT = 65_536` overflow guard, and 4-row RX transfer
//! fault rollback table (`Spec A8 §2.B`).

use super::conformance_driver::{STREAM_TRANSFER_FAULT_CASES, StreamConformance};

pub async fn run_stream_conformance_suite<D: StreamConformance>(driver: &D) {
    driver
        .verify_backpressure_blocks_at_frame_5_and_delivers_exact_256_canary_frames()
        .await;
    driver
        .verify_max_stream_credit_65536_overflow_rejected()
        .await;
    for case in STREAM_TRANSFER_FAULT_CASES {
        assert!(!case.name.is_empty());
        driver.verify_transfer_fault_case(case).await;
    }
}
