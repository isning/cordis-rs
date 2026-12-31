//! Foreground lifecycle for the pinned DSH Web composition.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::bail;
use anyhow::{Context as _, Result, ensure};
use cordis_core::{Context, FiberId, FiberState};
#[cfg(feature = "v8")]
use cordis_core::{FiberHandle, Plugin, PreparedPlugin};
#[cfg(feature = "v8")]
use cordis_executor::ForeignPlugin;
#[cfg(feature = "v8")]
use cordis_js_exact_prototype::{
    DshWebComposition, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
    V8LoaderBuiltinEntry, V8LoaderCatalogEntry, V8ManagedLoaderBridge, V8PackageModulePlugin,
};
use cordis_loader::ManagedLoad;
use cordis_loader::{EntryId, ManagedStartupState, plan::PluginEntry};
#[cfg(feature = "v8")]
use serde_json::json;
use serde_json::{Map, Value};
#[cfg(feature = "v8")]
use sha2::{Digest, Sha256};
#[cfg(feature = "v8")]
use std::sync::Arc;
use std::time::Duration;
#[cfg(feature = "v8")]
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::timeout;
use url::Url as ModuleSpecifier;

#[cfg(all(not(feature = "v8"), feature = "bun-catalog", target_os = "linux"))]
mod bun;

// Readiness belongs to the exact managed occurrences. Backend-specific
// settlement (including Include) still runs before publishing the URL.
fn check_admission(
    load: &ManagedLoad,
    ids: &BTreeMap<String, (EntryId, PluginEntry)>,
) -> Result<()> {
    for entry in load.startup() {
        if let ManagedStartupState::Failed { diagnostic } = entry.state() {
            let row = ids
                .iter()
                .find_map(|(key, (id, _))| (id == entry.id()).then_some(key));
            bail!("pinned Web row {row:?} failed admission: {diagnostic}");
        }
    }
    Ok(())
}

fn require_web_row(ids: &BTreeMap<String, (EntryId, PluginEntry)>, name: &str) -> Result<EntryId> {
    ids.get(name)
        .map(|(id, _)| id.clone())
        .with_context(|| format!("Web row {name} is missing"))
}

struct WebReadiness {
    rows: [(&'static str, EntryId, FiberId); 2],
}

impl WebReadiness {
    async fn wait(
        load: &ManagedLoad,
        ids: &BTreeMap<String, (EntryId, PluginEntry)>,
    ) -> Result<Self> {
        let row = |name| {
            let id = require_web_row(ids, name)?;
            let (fiber, _) = load
                .occurrence_state(&id)
                .with_context(|| format!("Web row {name} was not admitted"))?;
            Ok::<_, anyhow::Error>((name, id, fiber))
        };
        let ready = Self {
            rows: [row("webserver")?, row("connection")?],
        };
        for (name, id, fiber) in &ready.rows {
            loop {
                match Self::state(load, name, id, fiber)? {
                    FiberState::Active => break,
                    FiberState::Failed | FiberState::Disposed => {
                        bail!("Web row {name} failed or was disposed before readiness");
                    }
                    _ => {}
                }
                let observed = tokio::select! {
                    result = load.wait_occurrence_state(id, fiber, FiberState::Failed) => result,
                    result = load.wait_occurrence_state(id, fiber, FiberState::Disposed) => result,
                    result = load.wait_occurrence_state(id, fiber, FiberState::Active) => result,
                };
                observed.with_context(|| format!("Web row {name} changed occurrence"))??;
            }
        }
        ready.verify(load, ids)?;
        Ok(ready)
    }

    fn state(
        load: &ManagedLoad,
        name: &str,
        id: &EntryId,
        expected: &FiberId,
    ) -> Result<FiberState> {
        let (fiber, state) = load
            .occurrence_state(id)
            .with_context(|| format!("Web row {name} was removed before readiness"))?;
        ensure!(
            &fiber == expected,
            "Web row {name} changed occurrence before readiness"
        );
        Ok(state)
    }

    fn verify(
        &self,
        load: &ManagedLoad,
        ids: &BTreeMap<String, (EntryId, PluginEntry)>,
    ) -> Result<()> {
        for (name, id, fiber) in &self.rows {
            ensure!(
                Self::state(load, name, id, fiber)? == FiberState::Active,
                "Web row {name} left Active before readiness"
            );
        }
        for (name, (id, _)) in ids {
            ensure!(
                !matches!(load.occurrence_state(id), Some((_, FiberState::Failed))),
                "Web profile row {name} failed during convergence"
            );
        }
        Ok(())
    }
}

pub(super) const STARTUP_TIMEOUT: Duration = Duration::from_secs(40);
pub(super) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

async fn dispose_composition(
    root: &Context,
    managed: Option<&ManagedLoad>,
    drain_guest_effects: impl Future<Output = Vec<String>>,
    failures: &mut Vec<String>,
) {
    let graph = cordis_core::__internal::dispose_fiber_graph_with_outcomes_after(root, async {
        failures.extend(drain_guest_effects.await);
    })
    .await;
    match graph {
        Ok(outcomes) if !outcomes.is_empty() => {
            failures.push(format!("Core graph cleanup: {outcomes:?}"));
        }
        Err(error) => failures.push(format!("Core graph disposal: {error}")),
        Ok(_) => {}
    }
    if let Some(load) = managed
        && let Err(error) = load.dispose().await
    {
        failures.push(format!("managed disposal: {error}"));
    }
}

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

type ProfileInputs = (
    Map<String, Value>,
    Vec<Value>,
    BTreeMap<String, bool>,
    Option<String>,
);

async fn load_profile_environment(
    upstream: &Path,
    project_disabled: bool,
    terminate: &mut tokio::signal::unix::Signal,
    interrupt: &mut tokio::signal::unix::Signal,
) -> Result<ProfileInputs> {
    let node = env::var_os("CORDIS_T067_NODE").unwrap_or_else(|| "node".into());
    let mut command = tokio::process::Command::new(node);
    command
        .kill_on_drop(true)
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
        .arg(project_disabled.to_string());
    let output = tokio::select! {
        result = timeout(STARTUP_TIMEOUT, command.output()) => result
            .context("pinned Web profile initialization timed out")?
            .context("initialize pinned Web profile")?,
        _ = terminate.recv() => bail!("DSH Host interrupted during profile initialization"),
        _ = interrupt.recv() => bail!("DSH Host interrupted during profile initialization"),
    };
    ensure!(
        output.status.success(),
        "pinned Web profile initialization failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).context("decode pinned Web profile context")
}

#[cfg(feature = "v8")]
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

#[cfg(feature = "v8")]
struct WebLoad {
    managed: ManagedLoad,
    listener: EntryId,
    loader: FiberHandle,
    agent_loop: EntryId,
    mount: Option<FiberHandle>,
}

#[cfg(feature = "v8")]
fn startup_phase(capture_receipt: bool, stage: &str) {
    if capture_receipt {
        eprintln!("DSH startup phase: {stage}");
    }
}

#[cfg(feature = "v8")]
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
        V8GuestConfig::managed_loader_catalog_provider(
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
        .call_service_json(&loader, "loader", "activateEnvironment", vec![json!(true)])
        .await?;
    let disabled: BTreeMap<String, bool> = serde_json::from_value(
        executor
            .call_service_json(&loader, "loader", "effectiveDisabled", Vec::new())
            .await?,
    )?;
    let (plan, catalog, ids) = composition.into_managed_plan(&disabled)?;
    let listener = require_web_row(&ids, "webserver")?;
    let agent_loop = require_web_row(&ids, "agent-loop")?;
    phase("load-managed-plan");
    let web = managed.insert(WebLoad {
        managed: plan.load_managed(root, &catalog).await,
        listener,
        loader: loader.clone(),
        agent_loop,
        mount: None,
    });
    let load = &web.managed;
    check_admission(load, &ids)?;
    phase("settle-composition");
    bridge.bind(load.clone(), catalog, ids.clone());
    executor
        .call_service_json(&loader, "loader", "awaitComposition", Vec::new())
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
        .call_service_json(&loader, "loader", "awaitComposition", Vec::new())
        .await?;

    let web_readiness = WebReadiness::wait(load, &ids).await?;
    phase("read-web-origin");
    let origin = executor
        .call_service_json(&loader, "webServer", "getOrigin", Vec::new())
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
        .call_service_json(
            &loader,
            "connection",
            "authenticatedUrl",
            vec![json!(origin.join("/")?.as_str())],
        )
        .await?;
    let launch = launch.as_str().context("authenticated Web URL")?.to_owned();
    phase("await-bootstrap-include");
    executor
        .call_service_json(&loader, "loader", "awaitBootstrapInclude", Vec::new())
        .await?;
    web_readiness.verify(load, &ids)?;
    if !capture_receipt {
        return Ok((launch, None));
    }
    phase("capture-row-inventory");
    let inventory: Value = serde_json::from_slice(INVENTORY)?;
    let mut rows = Vec::new();
    for declaration in inventory["entries"].as_array().context("inventory rows")? {
        let id = declaration["id"].as_str().context("row id")?;
        let entry_id = require_web_row(&ids, id)?;
        let entry = load.entry(&entry_id);
        let disabled = *disabled
            .get(id)
            .with_context(|| format!("Web row {id} has no enablement decision"))?;
        let state = if disabled {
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
        let mut entry_file = cordis_bundle::safe_fs::open_regular_file(
            &upstream.join(path),
            cordis_bundle::safe_fs::SymlinkPolicy::Follow,
        )?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut entry_file, &mut hasher)?;
        let digest = hasher.finalize();
        let mut row = json!({"declaration": declaration, "builtEntrySha256": format!("{digest:x}"), "state": state});
        if declaration["enablement"] == "conditional" {
            row["condition"] = json!(!disabled);
        }
        rows.push(row);
    }
    Ok((
        launch,
        Some(json!({"pid": std::process::id(), "rows": rows})),
    ))
}

#[cfg(any(feature = "v8", all(feature = "bun-catalog", target_os = "linux")))]
pub async fn run() -> Result<()> {
    #[cfg(all(not(feature = "v8"), feature = "bun-catalog", target_os = "linux"))]
    {
        bun::run().await
    }
    #[cfg(feature = "v8")]
    {
        run_v8().await
    }
}

#[cfg(feature = "v8")]
fn should_drain_agent_loop<T: PartialEq>(
    id: &T,
    agent_loop: &T,
    state: Option<FiberState>,
) -> bool {
    id == agent_loop && state == Some(FiberState::Active)
}

#[cfg(feature = "v8")]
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
    let (environment, rows, _, _) =
        load_profile_environment(&upstream, false, &mut terminate, &mut interrupt).await?;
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
            STARTUP_TIMEOUT,
            start(&upstream, (mount, environment, rows), &root, domain, &executor, &mut managed, capture_receipt),
        ) => match result {
            Ok(result) => result,
            Err(error) => {
                executor.abort_foreground_execution();
                Err(error).context("pinned Web composition startup timed out")
            }
        },
        _ = async { tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} } } => {
            executor.abort_foreground_execution();
            Err(anyhow::anyhow!("DSH Host interrupted during startup"))
        },
    };
    let startup = match startup {
        Ok((launch, receipt)) => {
            use std::io::Write as _;
            let label = if capture_receipt {
                "cordis dsh ready"
            } else {
                "dsh web"
            };
            let publish = writeln!(std::io::stdout().lock(), "{label}: {launch}");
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
        Err(error) => Err(error),
    };
    let cleanup = async {
        let mut failures = Vec::new();
        if let Some(load) = &managed {
            for (stage, id) in [
                ("listener", &load.listener),
                ("Agent Loop", &load.agent_loop),
            ] {
                if let Some(entry) = load.managed.entry(id) {
                    if should_drain_agent_loop(id, &load.agent_loop, entry.state())
                        && let Err(error) = executor
                            .call_service_json(
                                &load.loader,
                                "loader",
                                "drainDshAgentLoop",
                                Vec::new(),
                            )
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
        dispose_composition(
            &root,
            managed.as_ref().map(|load| &load.managed),
            async {
                match executor.drain_foreground_effects(mount, loader).await {
                    Ok(outcomes) => outcomes,
                    Err(error) => vec![format!("guest Core effect drain: {error}")],
                }
            },
            &mut failures,
        )
        .await;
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
        let ledger_names: Vec<String> =
            serde_json::from_str(include_str!("../../../scripts/t082-terminal-ledger.json"))
                .expect("embedded terminal ledger schema");
        ensure!(
            ledger.as_object().is_some_and(|counts| {
                counts.len() == ledger_names.len()
                    && ledger_names.iter().all(|key| {
                        counts.get(key).is_some_and(|count| {
                            count.as_u64() == Some(0)
                                || (!cfg!(target_os = "linux")
                                    && matches!(
                                        key.as_str(),
                                        "nativeDescriptorReaders" | "nativeDescriptorWriters"
                                    )
                                    && count.is_null())
                        })
                    })
            }),
            "DSH pre-drop Domain ledger did not settle: {ledger}"
        );
        Ok::<_, anyhow::Error>(ledger.clone())
    };
    tokio::pin!(cleanup);
    let cleanup = match timeout(SHUTDOWN_TIMEOUT, cleanup.as_mut()).await {
        Ok(result) => result,
        Err(_) => {
            executor.abort_foreground_execution();
            let Ok(result) = timeout(Duration::from_secs(5), cleanup.as_mut()).await else {
                eprintln!("DSH shutdown timed out and V8 did not finish retiring");
                std::process::exit(1);
            };
            result.context("DSH shutdown timed out after interrupting V8")?;
            anyhow::bail!("DSH shutdown timed out after interrupting V8");
        }
    };
    let receipt = startup?;
    let ledger = cleanup?;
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

#[cfg(all(test, feature = "v8"))]
mod tests {
    use super::*;

    #[test]
    fn start_rejects_missing_profile_context_directory() {
        let domain = V8CompatibilityDomainId::new("dsh/foreground-start-check").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
            )
            .unwrap(),
        );
        let root = Context::new();
        let spec = ModuleSpecifier::parse("file:///nonexistent/package.json").unwrap();
        let mut managed = None;
        let env_map: Map<String, Value> =
            serde_json::from_value(json!({ "profileContext": {} })).unwrap();
        let result = futures::executor::block_on(start(
            Path::new("/nonexistent"),
            (spec, env_map, Vec::new()),
            &root,
            domain,
            &executor,
            &mut managed,
            false,
        ));
        drop(executor);
        assert!(result.is_err());
        assert!(should_drain_agent_loop(
            &"agent-loop",
            &"agent-loop",
            Some(FiberState::Active)
        ));
        assert!(!should_drain_agent_loop(
            &"listener",
            &"agent-loop",
            Some(FiberState::Active)
        ));
        assert!(!should_drain_agent_loop(&"agent-loop", &"agent-loop", None));
    }
}
