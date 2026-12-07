//! Full unchanged-R5 public-surface differential. Every scenario runs in a fresh
//! Compatibility Domain so one missing group cannot hide the remaining RED list.

use cordis_js_exact_prototype::run_r5_public_scenario_with_injected_loader_leak;
use cordis_js_exact_prototype::{probe_live_root_resource_ledger, run_r5_public_scenario};
use cordis_package::Sha256Digest;
use serde_json::Value;

const PINNED_FILES: &[(&str, &str)] = &[
    (
        "scenarios/surface.mjs",
        "b6925bf3bbc7ee10396742962a6a1374a5be95d73889c87f83197f65c34cd439",
    ),
    (
        "scenarios/context.mjs",
        "676058a02f83e9715190e1aba389b9572606e30513b7fad6cf0c9183b80d9f73",
    ),
    (
        "scenarios/components.mjs",
        "1d69e2507a4eedfb15a4f9fc681a1d81c493d390996f8abe2fdf330d3e31f877",
    ),
    (
        "scenarios/services.mjs",
        "14a39818a98228c7d4e8134fc96e147245de3fbb24b54519dbd28a991ac6417b",
    ),
    (
        "scenarios/events.mjs",
        "52d27d1c69824a41e22abbdf558c9724a6446e98c2bd18c9438fb775a74065a8",
    ),
    (
        "scenarios/effects.mjs",
        "aa9cd6b9e96c69361954dbdf7f4b17d20824222ed9440eeb0505785f29e5a126",
    ),
    (
        "scenarios/config-errors.mjs",
        "4af89a508c080f00f2bba974d8e729637efc230ea7048544dd799dd973aef0dc",
    ),
    (
        "scenarios/loader.mjs",
        "700dcfc5829db65cbb84e8bed92870bd59a1ad64bb01a8d5fde5222996a2487a",
    ),
    (
        "scenarios/modules.mjs",
        "a0a636a2b58d17274990fe9901ec29a4b8f401fb44259f109e5565d742ce280a",
    ),
    (
        "scenarios/utilities.mjs",
        "5d2c0c682fd1f447e4c7aca22fb1eaa9256b367fbefa03e3c741036d88dacb85",
    ),
    (
        "scenarios/logger.mjs",
        "b81240bc52b6bfc4977a607c41c0de16a71b83af7b55cd9eaff0bd93cbd5047f",
    ),
    (
        "modules/cycle-a.mjs",
        "2a8981789663dd2878ee6eded10894b74a2a98110d447a1bf0905fe1b7cfb206",
    ),
    (
        "modules/cycle-b.mjs",
        "e66f7020b74b51eb9f8c5b3ae5435adfd7299777b4f1428acf542a87c3588ddf",
    ),
    (
        "modules/loader-component.mjs",
        "7609f3c6ac9741c2c693fdeee49228c258a4a2447c50838029444bae02596b06",
    ),
    (
        "modules/singleton.mjs",
        "4ce3747330393007a2bfcd3bb2c4d7f398be6c120200fd7016ff7c62e9eca3a6",
    ),
    (
        "modules/tla.mjs",
        "7f7e6f387feeb00c18569cd7d0d078da2fa9db79aa4f4862a568b78e32bebdee",
    ),
    (
        "type-contract.ts",
        "8985e9ac349c9b39157211d5c54312a8ce49f8a9cc789ce0a559c1778013a49a",
    ),
];

const OFFICIAL: &str = include_str!("../artifacts/official-full-public-trace.json");
const SCENARIOS: &[(&str, &str)] = &[
    ("surface", "surface"),
    ("context", "context"),
    ("components", "components"),
    ("services", "services"),
    ("events", "events"),
    ("effects", "effects"),
    ("config-errors", "configErrors"),
    ("loader", "loader"),
    ("modules", "modules"),
    ("utilities", "utilities"),
    ("logger", "logger"),
];

#[tokio::test(flavor = "current_thread")]
async fn unchanged_r5_public_surface_matches_official_scenario_by_scenario() {
    let fixture_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    for &(path, expected) in PINNED_FILES {
        let bytes = std::fs::read(fixture_root.join(path)).expect("pinned R5 fixture bytes");
        assert_eq!(
            Sha256Digest::of(&bytes).to_hex(),
            expected,
            "fixture drift: {path}"
        );
    }
    let official: Value = serde_json::from_str(OFFICIAL).expect("official full R5 trace");
    let mut failures = Vec::new();
    let selected = std::env::var("R5_SCENARIO").ok();
    if let Some(selected) = &selected {
        assert!(
            SCENARIOS.iter().any(|&(scenario, _)| scenario == selected),
            "unknown R5_SCENARIO: {selected}"
        );
    }
    for &(scenario, oracle_key) in SCENARIOS {
        if selected.as_deref().is_some_and(|value| value != scenario) {
            continue;
        }
        match run_r5_public_scenario(scenario).await {
            Ok(target) if target == official[oracle_key] => {}
            Ok(target) => failures.push(format!(
                "{scenario}: target/oracle mismatch\ntarget={target}\noracle={}",
                official[oracle_key]
            )),
            Err(error) => failures.push(format!("{scenario}: {error:#}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[tokio::test(flavor = "current_thread")]
async fn authoritative_terminal_ledger_rejects_an_injected_loader_entry_leak() {
    let error = run_r5_public_scenario_with_injected_loader_leak("surface")
        .await
        .expect_err("an authoritative Loader entry leak must fail closed");
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("loaderEntries\":1"), "{diagnostic}");
}

#[tokio::test(flavor = "current_thread")]
async fn live_root_is_visible_in_core_and_executor_projection_ledgers() {
    let ledger = probe_live_root_resource_ledger()
        .await
        .expect("observe a live root before terminal disposal");
    assert_eq!(ledger["contextHandles"], 1);
    assert_eq!(ledger["runtimes"], 1);
    assert_eq!(ledger["runtimeOwners"], 1);
    assert_eq!(ledger["rootProjections"], 1);
    assert_eq!(ledger["jsRootProjections"], 1);
}

#[tokio::test(flavor = "current_thread")]
async fn loader_public_behavior_matches_the_official_oracle() {
    let oracle: Value = serde_json::from_str(include_str!(
        "../artifacts/official-loader-public-behavior.json"
    ))
    .expect("official loader behavior oracle");
    let bytes = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/scenarios/loader-public-behavior.mjs"),
    )
    .expect("loader behavior fixture");
    assert_eq!(Sha256Digest::of(&bytes).to_hex(), oracle["fixtureSha256"]);
    let target = run_r5_public_scenario("loader-public-behavior")
        .await
        .expect("execute unchanged discriminating loader fixture");
    assert_eq!(target, oracle["trace"]);
}
