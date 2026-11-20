//! Foreground lifecycle for the pinned DSH Web composition.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use anyhow::bail;
use anyhow::{Context as _, Result, ensure};
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use cordis_core::{Context, FiberHandle, FiberState, Plugin, PreparedPlugin};
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use cordis_executor::ForeignPlugin;
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use cordis_js_exact_prototype::{
    DshWebComposition, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
    V8LoaderBuiltinEntry, V8LoaderCatalogEntry, V8ManagedLoaderBridge, V8PackageModulePlugin,
};
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use cordis_loader::{EntryId, ManagedLoad, ManagedStartupState};
use deno_core::ModuleSpecifier;
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use serde_json::json;
use serde_json::{Map, Value};
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use sha2::{Digest, Sha256};
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use std::{sync::Arc, time::Duration};
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use tokio::signal::unix::{SignalKind, signal};
#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
use tokio::time::timeout;

#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
mod bun;

const INVENTORY: &[u8] =
    include_bytes!("../../../../../docs/research/cordis-rs/dsh-web-inventory.json");

fn file_url(path: &Path) -> Result<String> {
    ModuleSpecifier::from_file_path(path)
        .map(|url| url.to_string())
        .map_err(|()| anyhow::anyhow!("cannot construct a file URL for {}", path.display()))
}

fn profile_mount_package() -> Result<ModuleSpecifier> {
    let mount = match env::var_os("CORDIS_DSH_PROFILE_MOUNT") {
        Some(path) => PathBuf::from(path),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios/t072-profile-mount"),
    };
    let mount = mount
        .canonicalize()
        .context("locate DSH profile mount package")?;
    for (file, expected) in [
        (
            "package.json",
            include_bytes!("../../../fixtures/scenarios/t072-profile-mount/package.json")
                .as_slice(),
        ),
        (
            "index.js",
            include_bytes!("../../../fixtures/scenarios/t072-profile-mount/index.js").as_slice(),
        ),
    ] {
        ensure!(
            fs::read(mount.join(file)).with_context(|| format!("read DSH profile mount {file}"))?
                == expected,
            "DSH profile mount {file} differs from the compiled package"
        );
    }
    ModuleSpecifier::from_directory_path(mount)
        .map_err(|()| anyhow::anyhow!("invalid profile mount package path"))
}

#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
fn profile_environment(upstream: &Path) -> Result<(Map<String, Value>, Vec<Value>)> {
    let (environment, rows, _, _) = load_profile_environment(upstream, false)?;
    Ok((environment, rows))
}

type ProfileInputs = (
    Map<String, Value>,
    Vec<Value>,
    BTreeMap<String, bool>,
    Option<String>,
);

fn load_profile_environment(upstream: &Path, project_disabled: bool) -> Result<ProfileInputs> {
    // Use the pinned CLI's configuration-only initialization. Plugin activation
    // and ownership remain in Core, and the official profile stays in DSH_HOME.
    let node = env::var_os("CORDIS_T067_NODE").unwrap_or_else(|| "node".into());
    let output = std::process::Command::new(node)
        .args([
            "--input-type=module",
            "-e",
            r#"
const { prepareProfile, INSTALL_ANCHOR } = await import(process.argv[1]);
const profile = prepareProfile('web');
const { resolveDshHome } = await import(process.argv[2]);
const { composeEntries, readProfilePatches } = await import(process.argv[3]);
const profileContext = {
  name: 'web', dir: profile.dir, patchPath: profile.patchPath,
  installAnchor: INSTALL_ANCHOR, startedBundles: profile.layers.map(layer => layer.packageName),
  cwd: process.cwd(), home: resolveDshHome(), overlays: [],
  telemetryDisabledEnv: process.env.DSH_TELEMETRY_DISABLED,
};
const rows = composeEntries([readProfilePatches("dsh", profileContext, profile)]);
let disabled = {};
let nodeTypeParser = null;
if (process.argv[5] === 'true') {
  nodeTypeParser = process.binding('natives')['internal/deps/amaro/dist/index'];
  if (typeof nodeTypeParser !== 'string') throw new Error('configured Node lacks its bundled TypeScript parser');
  const { evaluate, isJsExpr } = await import(process.argv[4]);
  const environment = { profileContext };
  const ctx = { ...environment, get: name => environment[name] };
  disabled = Object.fromEntries(rows.map(row => [
    row.id, isJsExpr(row.disabled) ? Boolean(evaluate({ctx}, row.disabled.__jsExpr)) : Boolean(row.disabled),
  ]));
}
process.stdout.write(JSON.stringify([{profileContext}, rows, disabled, nodeTypeParser]));
"#,
        ])
        .arg(file_url(&upstream.join("apps/cli/lib/profile-boot.js"))?)
        .arg(file_url(
            &upstream.join("packages/util/home-paths/lib/index.js"),
        )?)
        .arg(file_url(
            &upstream.join("packages/boot/app-boot/lib/index.js"),
        )?)
        .arg(file_url(&upstream.join("vendor/loader/lib/index.js"))?)
        .arg(project_disabled.to_string())
        .output()
        .context("initialize pinned Web profile")?;
    ensure!(
        output.status.success(),
        "pinned Web profile initialization failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).context("decode pinned Web profile context")
}

#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
async fn provide(
    root: &Context,
    executor: &Arc<V8ActorExecutor>,
    name: &str,
    config: V8GuestConfig,
) -> Result<FiberHandle> {
    let plugin = ForeignPlugin::new(name, executor.clone());
    let definition = Plugin::prepare(&plugin, config)?;
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, definition))
        .await?;
    fiber.ready().await?;
    Ok(fiber)
}

#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
struct WebLoad {
    managed: ManagedLoad,
    listener: EntryId,
    loader: FiberHandle,
    agent_loop: EntryId,
    mount: Option<FiberHandle>,
}

#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
fn startup_phase(capture_receipt: bool, stage: &str) {
    if capture_receipt {
        eprintln!("DSH startup phase: {stage}");
    }
}

#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
async fn start(
    upstream: &Path,
    profile: (ModuleSpecifier, Map<String, Value>, Vec<Value>),
    root: &Context,
    domain: V8CompatibilityDomainId,
    executor: &Arc<V8ActorExecutor>,
    managed: &mut Option<WebLoad>,
    capture_receipt: bool,
) -> Result<(String, Option<Value>)> {
    let phase = |stage| startup_phase(capture_receipt, stage);
    phase("prepare-composition");
    let (mount_package, environment, rows) = profile;
    let profile_dir = PathBuf::from(
        environment["profileContext"]["dir"]
            .as_str()
            .context("Web profile directory")?,
    );
    let mut composition =
        DshWebComposition::prepare(upstream, INVENTORY, domain.clone(), executor.clone())?;
    composition.apply_profile_rows(&rows)?;
    let base_url = file_url(&upstream.join("packages/bundle/web-app/package.json"))?;
    let entries = composition
        .rows()
        .iter()
        .map(|row| {
            Ok(V8LoaderCatalogEntry::new(
                row.module(),
                &base_url,
                file_url(&upstream.join(row.entrypoint()))?,
            )
            .with_id(row.id())
            .with_disabled(row.disabled().clone()))
        })
        .collect::<Result<_>>()?;

    phase("provide-loader");
    let bridge = V8ManagedLoaderBridge::default();
    let loader = provide(
        root,
        executor,
        "environment/loader-catalog",
        V8GuestConfig::managed_loader_catalog_provider_with_builtins(
            domain.clone(),
            entries,
            environment,
            bridge.clone(),
            vec![V8LoaderBuiltinEntry::new(
                "group",
                file_url(&upstream.join("vendor/loader/lib/index.js"))?,
                "Group",
            )],
        )
        .with_catalog_package_service(upstream, &profile_dir, &composition.package_roots()),
    )
    .await?;
    phase("provide-cmdline");
    provide(
        root,
        executor,
        "environment/cmdline",
        V8GuestConfig::cmdline_provider(
            domain.clone(),
            ["--host", "127.0.0.1", "--port", "0", "--no-open"]
                .map(str::to_owned)
                .to_vec(),
        ),
    )
    .await?;
    phase("activate-environment");
    executor
        .call_service_json_with_args(&loader, "loader", "activateEnvironment", vec![json!(true)])
        .await?;
    let disabled: BTreeMap<String, bool> = serde_json::from_value(
        executor
            .call_service_json(&loader, "loader", "effectiveDisabled")
            .await?,
    )?;
    let (plan, catalog, ids) = composition.into_managed_plan(&disabled)?;
    phase("load-managed-plan");
    let web = managed.insert(WebLoad {
        managed: plan.load_managed(root, &catalog).await,
        listener: ids["webserver"].0.clone(),
        loader: loader.clone(),
        agent_loop: ids["agent-loop"].0.clone(),
        mount: None,
    });
    let load = &web.managed;
    for startup in load.startup() {
        if let ManagedStartupState::Failed { diagnostic } = startup.state() {
            let row = ids
                .iter()
                .find_map(|(key, (id, _))| (id == startup.id()).then_some(key));
            bail!("pinned Web row {row:?} failed admission: {diagnostic}");
        }
    }
    phase("settle-composition");
    bridge.bind(load.clone(), catalog, ids.clone());
    executor
        .call_service_json(&loader, "loader", "awaitComposition")
        .await?;
    phase("mount-profile");
    web.mount = Some(
        provide(
            root,
            executor,
            "environment/root-include",
            V8GuestConfig::package_module_plugin(
                domain,
                V8PackageModulePlugin::from_filesystem_package(mount_package.to_string())
                    .with_config(json!({
                        "originalProfile": true,
                        "path": profile_dir.join("cordis.yml"),
                        "module": file_url(&upstream.join("packages/boot/app-boot/lib/index.js"))?,
                        "moduleBaseUrl": file_url(&upstream.join("package.json"))?,
                    })),
            ),
        )
        .await?,
    );
    executor
        .call_service_json(&loader, "loader", "awaitComposition")
        .await?;

    phase("read-web-origin");
    let origin = executor
        .call_service_json(&loader, "webServer", "getOrigin")
        .await?;
    let origin = ModuleSpecifier::parse(origin.as_str().context("Web origin")?)?;
    ensure!(
        origin.scheme() == "http"
            && origin.host_str() == Some("127.0.0.1")
            && origin.port().is_some(),
        "Web listener did not bind to the requested loopback endpoint"
    );
    phase("create-launch-url");
    let launch = executor
        .call_service_json_with_args(
            &loader,
            "connection",
            "authenticatedUrl",
            vec![json!(origin.join("/")?.as_str())],
        )
        .await?;
    let launch = launch.as_str().context("authenticated Web URL")?.to_owned();
    phase("await-bootstrap-include");
    executor
        .call_service_json(&loader, "loader", "awaitBootstrapInclude")
        .await?;
    if !capture_receipt {
        return Ok((launch, None));
    }
    phase("capture-row-inventory");
    let inventory: Value = serde_json::from_slice(INVENTORY)?;
    let mut rows = Vec::new();
    for declaration in inventory["entries"].as_array().context("inventory rows")? {
        let id = declaration["id"].as_str().context("row id")?;
        let entry = load.entry(&ids[id].0);
        let state = if disabled[id] {
            ensure!(entry.is_none(), "disabled row {id} owns a live Fiber");
            "disabled"
        } else {
            ensure!(
                entry.and_then(|entry| entry.state()) == Some(FiberState::Active),
                "row {id} has no active Core Fiber"
            );
            "active"
        };
        let path = declaration["runtime"]["modulePath"]
            .as_str()
            .context("built entry path")?;
        let digest = Sha256::digest(fs::read(upstream.join(path))?);
        let mut row = json!({"declaration": declaration, "builtEntrySha256": format!("{digest:x}"), "state": state});
        if declaration["enablement"] == "conditional" {
            row["condition"] = json!(!disabled[id]);
        }
        rows.push(row);
    }
    Ok((
        launch,
        Some(json!({"pid": std::process::id(), "rows": rows})),
    ))
}

pub async fn run() -> Result<()> {
    #[cfg(all(feature = "bun-catalog", target_os = "linux"))]
    {
        bun::run().await
    }
    #[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
    {
        run_v8().await
    }
}

#[cfg(not(all(feature = "bun-catalog", target_os = "linux")))]
async fn run_v8() -> Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let upstream =
        PathBuf::from(env::var_os("CORDIS_T067_DSH_ROOT").context("CORDIS_T067_DSH_ROOT")?)
            .canonicalize()?;
    let receipt_path = env::var_os("CORDIS_T117_ROW_RECEIPT").map(PathBuf::from);
    let capture_receipt = receipt_path.is_some();
    startup_phase(capture_receipt, "validate-profile-mount");
    let mount = profile_mount_package()?;
    startup_phase(capture_receipt, "initialize-profile");
    let (environment, rows) = profile_environment(&upstream)?;
    let domain = V8CompatibilityDomainId::new("dsh/web-foreground")?;
    startup_phase(capture_receipt, "start-actor");
    let executor = Arc::new(V8ActorExecutor::start_dsh_host_domain(
        domain.clone(),
        [("@deepseek-ai/cordis".to_owned(), "cordis:host".parse()?)]
            .into_iter()
            .collect(),
        &upstream,
    )?);
    let root = Context::new();
    let mut managed = None;
    let startup = tokio::select! {
        result = timeout(
            Duration::from_secs(40),
            start(&upstream, (mount, environment, rows), &root, domain, &executor, &mut managed, capture_receipt),
        ) => result.context("pinned Web composition startup timed out").and_then(|result| result).map(Some),
        _ = terminate.recv() => Ok(None),
        _ = interrupt.recv() => Ok(None),
    };
    let startup = match startup {
        Ok(Some((launch, receipt))) => {
            use std::io::Write as _;
            let publish = writeln!(std::io::stdout().lock(), "dsh web: {launch}");
            if publish.is_ok() {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = interrupt.recv() => {}
                }
            }
            publish
                .map(|()| receipt)
                .context("publish authenticated Web URL")
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    let cleanup = timeout(Duration::from_secs(30), async {
        // Stop ingress and let the agent factory drain its owned transactions
        // while the Session, persistence and projection providers are live.
        let mut failures = Vec::new();
        if let Some(load) = &managed {
            for (stage, id) in [
                ("listener", &load.listener),
                ("Agent Loop", &load.agent_loop),
            ] {
                if let Some(entry) = load.managed.entry(id) {
                    if id == &load.agent_loop
                        && entry.state() == Some(FiberState::Active)
                        && let Err(error) = executor
                            .call_service_json(&load.loader, "loader", "drainDshAgentLoop")
                            .await
                    {
                        failures.push(format!("Agent Loop drain: {error}"));
                    }
                    match entry.remove().await {
                        Ok(removed) if !removed.terminal_cleanup_failures().is_empty() => {
                            failures.push(format!(
                                "{stage} Core cleanup: {:?}",
                                removed.terminal_cleanup_failures()
                            ));
                        }
                        Err(error) => failures.push(format!("{stage} removal: {error}")),
                        Ok(_) => {}
                    }
                }
            }
        }
        let mount = managed
            .as_ref()
            .and_then(|load| load.mount.as_ref())
            .map(FiberHandle::id);
        let loader = managed.as_ref().map(|load| load.loader.id());
        let outcomes = root
            .dispose_fiber_graph_with_outcomes_after(async {
                match executor.drain_foreground_effects(mount, loader).await {
                    Ok(outcomes) => failures.extend(outcomes),
                    Err(error) => failures.push(format!("guest Core effect drain: {error}")),
                }
            })
            .await;
        match outcomes {
            Ok(outcomes) if !outcomes.is_empty() => {
                failures.push(format!("Core graph cleanup: {outcomes:?}"))
            }
            Err(error) => failures.push(format!("Core graph disposal: {error}")),
            Ok(_) => {}
        }
        if let Some(load) = managed
            && let Err(error) = load.managed.dispose().await
        {
            failures.push(format!("managed disposal: {error}"));
        }
        if let Err(error) = executor.shutdown().await {
            failures.push(format!("actor shutdown: {error}"));
        }
        let terminal = executor.snapshot();
        if let Some(error) = terminal.terminal_cleanup_error() {
            failures.push(format!("actor terminal cleanup: {error}"));
        }
        ensure!(
            failures.is_empty(),
            "DSH shutdown failures: {}",
            failures.join(", ")
        );
        let runtime = root.runtime_snapshot();
        ensure!(
            runtime.fibers().len() == 1 && runtime.services().is_empty(),
            "DSH Core graph did not settle"
        );
        ensure!(
            terminal.terminal() == V8ActorTerminal::Closed
                && terminal.live_instances() == 0
                && terminal.live_context_handles() == 0
                && terminal.live_generation_handles() == 0
                && terminal.live_isolate_handles() == 0
                && terminal.unjoined_actor_threads() == 0,
            "DSH actor did not settle: {terminal:?}"
        );
        let ledger = terminal.terminal_domain_ledger();
        ensure!(
            ledger.as_object().is_some_and(|counts| {
                !counts.is_empty()
                    && counts.iter().all(|(key, count)| {
                        count.as_u64() == Some(0)
                            || (!cfg!(target_os = "linux")
                                && matches!(
                                    key.as_str(),
                                    "nativeDescriptorReaders" | "nativeDescriptorWriters"
                                )
                                && count.is_null())
                    })
            }),
            "DSH pre-drop Domain ledger did not settle: {ledger}"
        );
        Ok::<_, anyhow::Error>(ledger.clone())
    })
    .await
    .context("DSH shutdown timed out")?;
    let ledger = cleanup?;
    let receipt = startup?;
    if let (Some(path), Some(mut receipt)) = (receipt_path, receipt) {
        receipt["preDropDomainLedger"] = ledger;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        serde_json::to_writer(&mut file, &receipt)?;
    }
    Ok(())
}
