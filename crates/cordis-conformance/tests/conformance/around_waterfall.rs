//! Layer-3 conformance suite: `Around` waterfall onion ordering, single-shot
//! `next` duplicate-call rejection, and verbatim downstream failure preservation.

use super::conformance_driver::AroundWaterfallConformance;

pub async fn run_around_waterfall_suite<D: AroundWaterfallConformance>(driver: &D) {
    driver
        .verify_around_onion_ordering_duplicate_next_and_downstream_error_preservation()
        .await;
}
