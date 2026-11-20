//! Differential fixture and lifecycle tests for the disposable V8 prototype.

use cordis_js_exact_prototype::run_fixture_probe;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

#[tokio::test(flavor = "current_thread")]
async fn unchanged_context_and_module_fixtures_match_the_official_oracle() {
    let oracle: Value =
        serde_json::from_str(include_str!("../artifacts/official-selected-trace.json")).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let integrity = oracle["fixtureIntegrity"].as_object().unwrap();
    assert_eq!(integrity.len(), 6);
    for (path, pin) in integrity {
        let bytes = std::fs::read(fixtures.join(path)).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes)),
            pin["expected"],
            "{path}"
        );
    }

    let report = run_fixture_probe()
        .await
        .expect("compatibility-domain probe with an empty terminal ledger");
    assert_eq!(report.trace, oracle["trace"]);
    assert_eq!(report.counters.created_runtimes, 2);
    assert_eq!(report.counters.peak_live_runtimes, 2);
    assert_eq!(report.counters.live_runtimes, 0);
    assert_eq!(report.counters.live_context_handles, 0);
}
#[tokio::test(flavor = "current_thread")]
async fn repeated_domains_release_every_rust_owned_handle() {
    for _ in 0..20 {
        let report = run_fixture_probe()
            .await
            .expect("compatibility-domain probe");
        assert_eq!(report.counters.live_runtimes, 0);
        assert_eq!(report.counters.live_context_handles, 0);
        assert_eq!(report.counters.live_js_callbacks, None);
        assert_eq!(report.counters.live_resources, None);
    }
}
