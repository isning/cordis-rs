//! Layer-3 conformance suite: `Observer` / `Responder` / `Mapper` snapshot
//! dispatch, `Once` pre-consumption, closed-generation vs stale-registration,
//! `origin_tag` loop prevention, `4 MiB` prefix cap, and `event:subscribe:<prefix>` auth.

use super::conformance_driver::EventListenerConformance;

pub async fn run_event_and_prefix_suite<D: EventListenerConformance>(driver: &D) {
    driver
        .verify_observer_responder_mapper_snapshot_and_once()
        .await;
    driver
        .verify_closed_generation_dispatch_and_stale_registration_removal()
        .await;
    driver
        .verify_origin_tag_loop_prevention_prefix_cap_and_subscribe_auth()
        .await;
}
