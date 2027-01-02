//! Local performance samples. Run through scripts/benchmark-runtime.sh.

use anyhow::{Context as _, Result, ensure};
use cordis_backend_v8::{
    V8ActorExecutor, V8ActorSnapshot, V8ActorTerminal, V8GuestConfig, run_fixture_probe,
};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_foreign::ForeignPlugin;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Instant;

fn stage(name: &str) -> Instant {
    println!("{}", json!({"phase": name, "status": "started"}));
    Instant::now()
}

fn elapsed(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).expect("sample fits in u64")
}

#[cfg(target_os = "linux")]
fn rss_kib() -> Result<u64> {
    let status = std::fs::read_to_string("/proc/self/status").context("read Linux process RSS")?;
    let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"));
    let mut fields = line.context("VmRSS field missing")?.split_whitespace();
    let value = fields.next().context("VmRSS value missing")?.parse()?;
    ensure!(fields.next() == Some("kB"), "unexpected VmRSS unit");
    Ok(value)
}

#[cfg(not(target_os = "linux"))]
fn rss_kib() -> Result<u64> {
    Ok(0)
}

fn terminal(snapshot: &V8ActorSnapshot, expected: V8ActorTerminal) -> Result<Value> {
    let counts = json!({
        "domains": snapshot.live_domains(),
        "instances": snapshot.live_instances(),
        "leases": snapshot.live_domain_leases(),
        "ownerLease": u8::from(snapshot.owner_lease_live()),
        "contexts": snapshot.live_context_handles(),
        "explicitRuntimes": snapshot.live_explicit_runtimes(),
        "generations": snapshot.live_generation_handles(),
        "functionEffects": snapshot.live_function_effects(),
        "componentEffects": snapshot.live_component_effects(),
        "effectCallbacks": snapshot.live_effect_callbacks(),
        "effectChildren": snapshot.live_effect_children(),
        "effectTokens": snapshot.live_effect_tokens(),
        "foreignContexts": snapshot.live_foreign_contexts(),
        "serviceValues": snapshot.live_service_values(),
        "portableProviders": snapshot.live_portable_providers(),
        "capabilityOwned": snapshot.live_capability_owned(),
        "capabilityRefs": snapshot.live_capability_refs(),
        "capabilitySenders": snapshot.live_capability_senders(),
        "capabilityReceivers": snapshot.live_capability_receivers(),
        "portableInvocations": snapshot.live_portable_invocations(),
        "portableEventWaterfalls": snapshot.live_portable_event_waterfalls(),
        "mixinRegistrations": snapshot.live_mixin_registrations(),
        "childFibers": snapshot.live_child_fibers(),
        "retainedChildRecords": snapshot.retained_child_records(),
        "retainedRegistryIdentities": snapshot.retained_registry_identities(),
        "jsRegistryRuntimeProjections": snapshot.js_registry_runtime_projections(),
        "jsChildFiberProjections": snapshot.js_child_fiber_projections(),
        "dispatchSessions": snapshot.live_dispatch_sessions(),
        "eventCallbacks": snapshot.live_event_callbacks(),
        "eventRegistrations": snapshot.live_event_registrations(),
        "nextTokens": snapshot.live_next_tokens(),
        "preparedConfigs": snapshot.live_prepared_configs(),
        "isolates": snapshot.live_isolate_handles(),
        "unjoinedThreads": snapshot.unjoined_actor_threads(),
    });
    let observed = json!({"state": format!("{:?}", snapshot.terminal()), "counts": counts});
    println!("{}", json!({"terminal": observed}));
    ensure!(
        snapshot.terminal() == expected
            && counts
                .as_object()
                .unwrap()
                .values()
                .all(|v| v.as_u64() == Some(0)),
        "unexpected terminal actor state: {observed}"
    );
    Ok(observed)
}

async fn actor_sample() -> Result<Value> {
    let started = stage("actor-start");
    let actor = Arc::new(V8ActorExecutor::start().context("actor-start")?);
    let actor_start_ns = elapsed(started);

    let result = async {
        let started = stage("runtime-create");
        let root = Context::new();
        let runtime_create_ns = elapsed(started);

        stage("prepare");
        let plugin = ForeignPlugin::new("benchmark/v8-actor", actor.clone());
        let definition =
            Plugin::prepare(&plugin, V8GuestConfig::selected_fixture()).context("prepare")?;
        let prepared = PreparedPlugin::from_input(plugin, definition);
        let started = stage("first-apply");
        let fiber = root.spawn(prepared).await.context("first-apply")?;
        let first_apply_ns = elapsed(started);
        ensure!(
            fiber.state() == FiberState::Active,
            "first-apply did not settle Active"
        );

        stage("active-ledger");
        let live = actor.snapshot();
        ensure!(
            live.terminal() == V8ActorTerminal::Running
                && live.live_domains() == 1
                && live.live_instances() == 1,
            "expected one live actor domain and instance: {live:?}"
        );
        println!(
            "{}",
            json!({
                "activeActor": {
                    "domains": live.live_domains(), "instances": live.live_instances(),
                    "isolates": live.live_isolate_handles(),
                    "unjoinedThreads": live.unjoined_actor_threads(),
                }
            })
        );

        stage("active-rss");
        let active_rss_kib = rss_kib()?;
        let started = stage("fiber-dispose");
        fiber.dispose().await.context("fiber-dispose")?;
        let fiber_dispose_ns = elapsed(started);
        let graph = root.runtime_snapshot();
        ensure!(
            graph.fibers().len() == 1 && graph.services().is_empty(),
            "fiber disposal left resources in the host Runtime"
        );
        Ok::<_, anyhow::Error>((
            runtime_create_ns,
            first_apply_ns,
            active_rss_kib,
            fiber_dispose_ns,
        ))
    }
    .await;

    if let Err(error) = &result {
        println!("{}", json!({"operationError": format!("{error:#}")}));
    }
    let started = stage("actor-shutdown");
    let shutdown = actor.shutdown().await.context("actor-shutdown");
    let actor_shutdown_ns = elapsed(started);
    let terminal = terminal(&actor.snapshot(), V8ActorTerminal::Closed);
    shutdown?;
    let (runtime_create_ns, first_apply_ns, active_rss_kib, fiber_dispose_ns) = result?;
    Ok(json!({
        "actorStartNs": actor_start_ns, "runtimeCreateNs": runtime_create_ns,
        "firstApplyNs": first_apply_ns, "activeRssKiB": active_rss_kib,
        "fiberDisposeNs": fiber_dispose_ns, "actorShutdownNs": actor_shutdown_ns,
        "terminal": terminal?,
    }))
}

async fn interrupt_sample() -> Result<Value> {
    stage("interrupt-actor-start");
    let actor = Arc::new(V8ActorExecutor::start().context("interrupt-actor-start")?);
    let (config, checkpoint) = V8GuestConfig::checkpointed_infinite_apply();
    stage("interrupt-prepare");
    let plugin = ForeignPlugin::new("benchmark/t116-interrupt", actor.clone());
    let definition = Plugin::prepare(&plugin, config).context("interrupt-prepare")?;
    let root = Context::new();
    let spawn_root = root.clone();
    let mut spawning = tokio::spawn(async move {
        spawn_root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
    });
    stage("interrupt-checkpoint");
    tokio::select! {
        () = checkpoint.wait_entered() => {},
        early = &mut spawning => anyhow::bail!("apply settled before guest checkpoint: {early:?}"),
    }
    ensure!(
        actor.actor_turn_active_for_test(),
        "interrupt checkpoint has no active turn"
    );
    let started = stage("interrupt-retirement");
    let interrupted = actor.interrupt().await.context("interrupt-retirement");
    let interrupt_retirement_ns = elapsed(started);
    let terminal = terminal(&actor.snapshot(), V8ActorTerminal::Interrupted);
    interrupted?;
    stage("interrupt-activation-outcome");
    let error = spawning
        .await
        .context("join interrupted activation")?
        .err()
        .context("interrupted activation unexpectedly succeeded")?
        .to_string();
    ensure!(
        error.contains("V8 guest was interrupted during activate"),
        "{error}"
    );
    let graph = root.runtime_snapshot();
    ensure!(
        graph.fibers().len() == 1 && graph.services().is_empty(),
        "interrupted activation left resources in the host Runtime"
    );
    Ok(json!({
        "interruptRetirementNs": interrupt_retirement_ns,
        "activationError": error, "terminal": terminal?,
    }))
}

use crate::harness::{self, cordis_test};

cordis_test! {
    timeout_ms = 60_000,
    async fn performance() {
        if std::env::var_os("CORDIS_BENCHMARK_WARM_SAMPLES").is_none() { return; }
        run_performance().await.expect("performance benchmark");
    }
}

async fn run_performance() -> Result<()> {
    let warm: usize = std::env::var("CORDIS_BENCHMARK_WARM_SAMPLES")?.parse()?;
    ensure!(warm > 0, "CORDIS_BENCHMARK_WARM_SAMPLES must be positive");
    for iteration in 0..=warm {
        println!(
            "{}",
            json!({
                "iteration": iteration,
                "temperature": if iteration == 0 { "process-first" } else { "process-warm" },
            })
        );
        stage("baseline-rss");
        let baseline_rss_kib = rss_kib()?;
        let actor = actor_sample().await?;
        stage("direct-fixture-bridge");
        let bridge = run_fixture_probe().await.context("direct-fixture-bridge")?;
        println!("{}", json!({"directFixtureCounters": bridge.counters}));
        ensure!(
            bridge.counters.created_runtimes > 0
                && bridge.counters.live_runtimes == 0
                && bridge.counters.live_context_handles == 0
                && !bridge.sync_bridge_ns.is_empty(),
            "direct fixture did not exercise and release its bridge resources"
        );
        let interrupt = interrupt_sample().await?;
        stage("terminal-rss");
        println!(
            "{}",
            json!({
                "iteration": iteration, "status": "complete",
                "baselineRssKiB": baseline_rss_kib, "terminalRssKiB": rss_kib()?,
                "actor": actor, "syncBridgeNs": bridge.sync_bridge_ns, "bridge": bridge.measurements, "bridgeCounters": bridge.counters,
                "interrupt": interrupt,
            })
        );
    }
    Ok(())
}
