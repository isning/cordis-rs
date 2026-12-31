//! Generate repeatable performance and leak evidence for the disposable prototype.

use anyhow::{Context, Result};
use cordis_js_exact_prototype::{LeakCounters, Measurements, ProbeReport, run_fixture_probe};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProbeArtifact {
    schema_version: u32,
    profile: &'static str,
    iterations: usize,
    trace: Value,
    trace_stable: bool,
    all_implemented_leak_counters_zero: bool,
    counters: Vec<LeakCounters>,
    measurements: Vec<Measurements>,
    summary: Summary,
    unmeasured: [&'static str; 3],
    implemented_leak_counters: [&'static str; 2],
    unavailable_leak_counters: [&'static str; 3],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    actor_isolate_start_us: Distribution,
    module_evaluation_us: Distribution,
    explicit_runtime_create_us: Distribution,
    sync_bridge_us: Distribution,
    sync_bridge_ns: Distribution,
    cleanup_us: Distribution,
    steady_rss_kib: Distribution,
}

#[derive(Serialize)]
struct Distribution {
    count: usize,
    min: u64,
    p50: u64,
    p95: u64,
    max: u64,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let output = PathBuf::from(
        args.next()
            .context("usage: cordis-js-exact-probe OUTPUT [ITERATIONS]")?,
    );
    let iterations = args
        .next()
        .map(|value| {
            value
                .to_str()
                .context("ITERATIONS must be valid UTF-8")?
                .parse::<usize>()
                .context("ITERATIONS must be a positive integer")
        })
        .transpose()?
        .unwrap_or(20);
    anyhow::ensure!(iterations > 0, "ITERATIONS must be positive");

    anyhow::ensure!(
        args.next().is_none(),
        "usage: cordis-js-exact-probe OUTPUT [ITERATIONS]"
    );

    let mut reports = Vec::new();
    reports
        .try_reserve_exact(iterations)
        .context("cannot reserve storage for the requested probe iterations")?;
    for _ in 0..iterations {
        reports.push(run_fixture_probe().await?);
    }
    let first_trace = reports[0].trace.clone();
    let trace_stable = reports.iter().all(|report| report.trace == first_trace);
    let all_implemented_leak_counters_zero = reports.iter().all(implemented_leaks_are_zero);
    let artifact = ProbeArtifact {
        schema_version: 1,
        profile: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        iterations,
        trace: first_trace,
        trace_stable,
        all_implemented_leak_counters_zero,
        counters: reports
            .iter()
            .map(|report| report.counters.clone())
            .collect(),
        summary: summarize(&reports),
        measurements: reports
            .into_iter()
            .map(|report| report.measurements)
            .collect(),
        unmeasured: ["firstApply", "asyncBridge", "interruptLatency"],
        implemented_leak_counters: ["rustRuntime", "rustContextHandle"],
        unavailable_leak_counters: ["arbitraryJsObject", "jsCallback", "resource"],
    };
    let target = if output
        .parent()
        .is_none_or(|parent| parent.as_os_str().is_empty())
    {
        Path::new(".").join(&output)
    } else {
        output
    };
    cordis_bundle::safe_fs::ensure_parent_dirs_nofollow(&target)?;
    let payload = format!("{}\n", serde_json::to_string_pretty(&artifact)?);
    cordis_bundle::safe_fs::write_file_atomic(&target, payload.as_bytes(), 0o600)?;
    Ok(())
}

fn implemented_leaks_are_zero(report: &ProbeReport) -> bool {
    report.counters.live_runtimes == 0 && report.counters.live_context_handles == 0
}

fn summarize(reports: &[ProbeReport]) -> Summary {
    Summary {
        actor_isolate_start_us: distribution(
            reports
                .iter()
                .map(|r| r.measurements.actor_isolate_start_us),
        ),
        module_evaluation_us: distribution(
            reports.iter().map(|r| r.measurements.module_evaluation_us),
        ),
        explicit_runtime_create_us: distribution(
            reports
                .iter()
                .flat_map(|r| r.measurements.explicit_runtime_create_us.iter().copied()),
        ),
        sync_bridge_us: distribution(
            reports
                .iter()
                .flat_map(|r| r.measurements.sync_bridge_us.iter().copied()),
        ),
        sync_bridge_ns: distribution(
            reports
                .iter()
                .flat_map(|r| r.sync_bridge_ns.iter().copied()),
        ),
        cleanup_us: distribution(
            reports
                .iter()
                .flat_map(|r| r.measurements.cleanup_us.iter().copied()),
        ),
        steady_rss_kib: distribution(reports.iter().filter_map(|r| r.measurements.steady_rss_kib)),
    }
}

fn distribution(values: impl IntoIterator<Item = u64>) -> Distribution {
    let mut values: Vec<u64> = values.into_iter().collect();
    values.sort_unstable();
    Distribution {
        count: values.len(),
        min: values.first().copied().unwrap_or(0),
        p50: percentile(&values, 50),
        p95: percentile(&values, 95),
        max: values.last().copied().unwrap_or(0),
    }
}

fn percentile(values: &[u64], percentile: usize) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let index = ((values.len() - 1) * percentile).div_ceil(100);
    values[index]
}
