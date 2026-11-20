use super::{INVENTORY, file_url, load_profile_environment, profile_mount_package};
use anyhow::{Context as _, Result, bail, ensure};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::{ForeignPlugin, embedded_bun::WorkerConfig};
use cordis_js_exact_prototype::{BunRuntime, DshWebComposition};
use cordis_loader::ManagedStartupState;
use serde_json::json;
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::timeout;

fn worker_modules() -> Result<PathBuf> {
    if let Some(path) = env::var_os("CORDIS_BUN_HOST_MODULES") {
        return Ok(PathBuf::from(path).canonicalize()?);
    }

    let executable = env::current_exe().context("locate Bun Host executable")?;
    let installed = executable.with_file_name("bun-host");
    let modules = if installed.try_exists()? {
        installed
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
    }
    .canonicalize()
    .context("locate Bun Host modules")?;

    macro_rules! check_module {
        ($name:literal) => {
            ensure!(
                std::fs::read(modules.join($name))
                    .with_context(|| format!("read Bun Host module {}", $name))?
                    == include_bytes!(concat!("../../", $name)),
                "Bun Host module {} differs from the compiled file",
                $name
            );
        };
    }
    check_module!("bridge_bun.mjs");
    check_module!("bun_dsh_environment.mjs");
    check_module!("bun_dsh_loader.mjs");
    check_module!("bun_dsh_packages.mjs");
    check_module!("bun_host_modules.mjs");
    check_module!("bun_node_types.mjs");
    check_module!("bun_package_activation.mjs");
    check_module!("bun_timer_ownership.mjs");
    check_module!("bun_worker_controller.mjs");
    check_module!("bun_worker_entry.mjs");
    check_module!("bun_worker_host.mjs");
    check_module!("bun_worker_runtime.mjs");
    check_module!("host.js");
    Ok(modules)
}

pub(super) async fn run() -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let upstream =
        PathBuf::from(env::var_os("CORDIS_T067_DSH_ROOT").context("CORDIS_T067_DSH_ROOT")?)
            .canonicalize()?;
    let modules = worker_modules()?;
    let mount = profile_mount_package()?
        .join("index.js")?
        .to_file_path()
        .map_err(|()| anyhow::anyhow!("invalid profile mount entrypoint"))?;
    let (environment, rows, disabled, node_types) = load_profile_environment(&upstream, true)?;
    eprintln!("DSH Bun startup phase: start-runtime");
    let runtime =
        BunRuntime::start_with_node_types(&modules, node_types.context("Node TypeScript parser")?)
            .await?;
    let root = Context::new();
    let executor = runtime.executor();
    let mut managed = None;
    let mut shutdown_rows = None;
    let mut provider_fiber = None;
    let mut mount_fiber = None;
    let initialize = async {
        eprintln!("DSH Bun startup phase: provide-environment");
        let profile_dir = PathBuf::from(
            environment["profileContext"]["dir"]
                .as_str()
                .context("profile directory")?,
        );
        let mut composition = DshWebComposition::inspect_and_prepare_bun(
            &upstream,
            INVENTORY,
            &runtime,
            &disabled,
            &profile_dir,
        )
        .await?;
        composition.apply_profile_rows(&rows)?;
        let modules_by_name: std::collections::BTreeMap<_, _> = composition
            .rows()
            .iter()
            .map(|row| (row.module(), upstream.join(row.entrypoint())))
            .collect();
        let package_roots = composition.package_roots();
        let provider = ForeignPlugin::new("environment/bun-web", executor.clone());
        let definition = Plugin::prepare(
            &provider,
            WorkerConfig {
                module: modules.join("bun_dsh_environment.mjs"),
                config: Some(json!({
                    "environment": environment,
                    "loader": { "upstream": upstream, "modules": modules_by_name, "rows": rows, "disabled": disabled },
                    "packageRoots": package_roots,
                    "args": ["--host", "127.0.0.1", "--port", "0", "--no-open"],
                })),
                config_source: None,
                loader_occurrence: None,
            },
        )?;
        let provider = root
            .spawn(PreparedPlugin::from_input(provider, definition))
            .await?;
        provider_fiber = Some(provider.id());
        provider.ready().await?;

        eprintln!("DSH Bun startup phase: load-managed-plan");
        let (plan, catalog, ids) = composition.into_managed_plan(&disabled)?;
        let load = managed.insert(plan.load_managed(&root, &catalog).await);
        shutdown_rows = Some((ids["webserver"].0.clone(), ids["agent-loop"].0.clone()));
        let admitted = !load
            .startup()
            .iter()
            .any(|entry| matches!(entry.state(), ManagedStartupState::Failed { .. }));
        runtime.settle_loader(admitted).await?;
        for entry in load.startup() {
            if let ManagedStartupState::Failed { diagnostic } = entry.state() {
                let row = ids
                    .iter()
                    .find_map(|(key, (id, _))| (id == entry.id()).then_some(key));
                bail!("pinned Web row {row:?} failed admission: {diagnostic}");
            }
        }
        eprintln!("DSH Bun startup phase: await-web-services");
        for name in ["webserver", "connection"] {
            let entry = load
                .entry(&ids[name].0)
                .with_context(|| format!("Bun Web row {name} was not admitted"))?;
            if entry.state() != Some(FiberState::Active) {
                // Admit-all may observe Pending while a required provider is
                // still publishing. Wait on Core's state revision within the
                // existing foreground startup deadline.
                tokio::select! {
                    biased;
                    _ = entry.wait_state(FiberState::Failed, Duration::MAX) => {
                        bail!("Bun Web row {name} failed before readiness");
                    }
                    _ = entry.wait_state(FiberState::Disposed, Duration::MAX) => {
                        bail!("Bun Web row {name} disposed before readiness");
                    }
                    result = entry.wait_state(FiberState::Active, Duration::MAX) => {
                        result.context("Bun Web row was replaced during readiness")??;
                    }
                }
            }
            ensure!(
                entry.state() == Some(FiberState::Active),
                "Bun Web row {name} left Active before readiness"
            );
        }
        runtime.bind_managed_loader(load.clone(), catalog, ids);
        eprintln!("DSH Bun startup phase: mount-profile");
        let plugin = ForeignPlugin::new("environment/root-include", executor.clone());
        let definition = Plugin::prepare(
            &plugin,
            WorkerConfig {
                module: mount,
                config: Some(json!({
                    "originalProfile": true,
                    "path": profile_dir.join("cordis.yml"),
                    // Bun follows the upstream TypeScript path alias for
                    // dependency imports. Bootstrap through the same app-boot module.
                    "module": file_url(&upstream.join("packages/boot/app-boot/src/index.ts"))?,
                    "moduleBaseUrl": file_url(&upstream.join("package.json"))?,
                })),
                config_source: None,
                loader_occurrence: None,
            },
        )?;
        let mounted = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await?;
        mount_fiber = Some(mounted.id());
        mounted.ready().await?;
        Ok::<_, anyhow::Error>(())
    };

    let mut startup = tokio::select! {
        result = timeout(Duration::from_secs(40), initialize) => match result {
            Ok(result) => result,
            Err(error) => {
                runtime.interrupt().and(
                    Err(error).context("pinned Bun Web composition startup timed out"),
                )
            }
        },
        _ = terminate.recv() => {
            runtime.interrupt().and(Err(anyhow::anyhow!("Bun Host interrupted during startup")))
        },
        _ = interrupt.recv() => {
            runtime.interrupt().and(Err(anyhow::anyhow!("Bun Host interrupted during startup")))
        },
    };

    if startup.is_ok() {
        eprintln!("DSH Bun startup phase: ready");
        startup = runtime.publish_stdout().await;
    }
    if startup.is_ok() {
        startup = tokio::select! {
            _ = terminate.recv() => Ok(()),
            _ = interrupt.recv() => runtime.interrupt().and(Err(anyhow::anyhow!(
                "Bun Host hard-interrupted after readiness"
            ))),
        };
    }

    let cleanup = async {
        let mut failures = Vec::new();
        if let (Some(load), Some((listener, agent_loop))) = (&managed, &shutdown_rows) {
            // Stop network ingress and join Agent Loop drivers before the
            // graph-wide generation gate closes on their dependent plugins.
            if let Some(fiber) = load.entry(listener).and_then(|entry| entry.fiber_id()) {
                failures.extend(runtime.drain_fiber_effects(&fiber).await);
            }
            if load.entry(agent_loop).and_then(|entry| entry.state()) == Some(FiberState::Active)
                && let Err(error) = runtime.drain_agent_loop().await
            {
                failures.push(format!("Agent Loop drain: {error}"));
            }
        }
        // A provider withdrawal can retire dependent Contexts. Drain guest
        // Effects before that transition, including the listener's close.
        let graph = root
            .dispose_fiber_graph_with_outcomes_after(async {
                let deferred: Vec<_> = mount_fiber.into_iter().chain(provider_fiber).collect();
                failures.extend(runtime.drain_effects(&deferred).await);
            })
            .await;
        match graph {
            Ok(outcomes) if !outcomes.is_empty() => {
                failures.push(format!("Core graph cleanup: {outcomes:?}"))
            }
            Err(error) => failures.push(format!("Core graph disposal: {error}")),
            Ok(_) => {}
        }
        if let Some(load) = managed.take()
            && let Err(error) = load.dispose().await
        {
            failures.push(format!("managed disposal: {error}"));
        }
        failures
    };
    let mut failures = {
        tokio::pin!(cleanup);
        match timeout(Duration::from_secs(30), cleanup.as_mut()).await {
            Ok(failures) => failures,
            Err(_) => {
                // Resume the same cleanup transaction after fencing the
                // guest. Dropping it here could leave Core lifecycle work
                // waiting for callbacks in the Worker that stalled.
                runtime.interrupt()?;
                let mut failures = cleanup.await;
                failures.insert(
                    0,
                    "Bun DSH cleanup timed out; Worker interrupted".to_owned(),
                );
                failures
            }
        }
    };
    drop(executor);
    let ledger = match runtime.close().await {
        Ok(ledger) => Some(ledger),
        Err(error) => {
            failures.push(format!("Bun Worker close: {error}"));
            None
        }
    };
    let cleanup = if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{}", failures.join("\n")))
    };
    if let Err(error) = &cleanup {
        eprintln!("DSH Bun cleanup failed: {error:#}");
    }
    startup?;
    cleanup?;
    if let Some(path) = env::var_os("CORDIS_BUN_TERMINAL_RECEIPT") {
        use std::io::Write;
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        let receipt = json!({
            "pid": std::process::id(),
            "workerJoined": true,
            "coreProjectionLedger": ledger.expect("successful closure measured the ledger"),
        });
        serde_json::to_writer_pretty(&mut output, &receipt)?;
        writeln!(output)?;
    }
    Ok(())
}
