//! Layer-3 conformance suite: `ServiceRealm` invisibility, cross-generation
//! `Scope`/`ServiceRealm` handle rejection, multi-hop `CallerTlsState`
//! propagation & `Event`/`spawn_task` clearing, and zero handle burn on rejection.

use super::conformance_driver::IsolationAndCallerTlsConformance;

pub async fn run_isolation_and_caller_tls_suite<D: IsolationAndCallerTlsConformance>(driver: &D) {
    driver
        .verify_cross_service_realm_invisibility_and_cross_generation_handle_rejection()
        .await;
    driver
        .verify_caller_identity_and_permission_propagation_and_event_task_clearing()
        .await;
    driver.verify_rejected_calls_burn_zero_handles().await;
}
