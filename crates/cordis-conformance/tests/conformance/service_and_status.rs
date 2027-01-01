//! Layer-3 conformance suite: `ContractFingerprint` mismatch, 15-branch
//! wildcard-free `AbiStatusCode` bijection table, outbound `emit`/`log`,
//! and `64` vs `65` nesting depth enforcement.

use super::conformance_driver::{
    ALL_15_STATUS_ROUNDTRIP_CASES, BackendConformanceDriver, status_discriminant_no_wildcard,
};
use cordis_plugin_abi::v1::AbiStatusCode;

pub async fn run_service_and_status_suite<D: BackendConformanceDriver>(driver: &D) {
    assert_eq!(ALL_15_STATUS_ROUNDTRIP_CASES.len(), 15);
    for case in ALL_15_STATUS_ROUNDTRIP_CASES {
        assert_eq!(
            status_discriminant_no_wildcard(case.status),
            case.raw_u32,
            "{}: wildcard-free discriminant mismatch",
            case.name
        );
        assert_eq!(
            AbiStatusCode::from_u32(case.raw_u32),
            Some(case.status),
            "{}: from_u32 roundtrip mismatch",
            case.name
        );
        assert_eq!(
            case.status.default_code(),
            case.expected_default_code,
            "{}: default_code mismatch",
            case.name
        );
        driver.verify_status_bijection_case(case).await;
    }
    assert_eq!(AbiStatusCode::from_u32(15), None);
    assert_eq!(AbiStatusCode::from_u32(u32::MAX), None);

    driver.verify_contract_fingerprint_mismatch_rejected().await;
    driver.verify_outbound_emit_and_log().await;
    driver
        .verify_nesting_depth_64_accepted_and_65_rejected()
        .await;
}
