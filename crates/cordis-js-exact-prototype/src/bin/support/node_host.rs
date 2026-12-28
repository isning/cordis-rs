use anyhow::{Context as _, Result, ensure};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8EnvironmentProfile, V8GuestConfig,
    V8PackageModulePlugin,
};
use deno_core::ModuleSpecifier;
use std::fs::OpenOptions;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub async fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let package = PathBuf::from(args.next().context("PACKAGE_ROOT is required")?);
    let json = args.next().context("CONFIG_JSON is required")?;
    let mut request: serde_json::Value =
        serde_json::from_str(json.to_str().context("CONFIG_JSON must be UTF-8")?)?;
    let hold_after_shutdown = match args.next().as_deref() {
        None => false,
        Some(value) if value == "--hold-after-shutdown" => true,
        Some(_) => anyhow::bail!("unexpected extra argument"),
    };
    ensure!(args.next().is_none(), "unexpected extra argument");
    let mut config = request
        .get_mut("plugin")
        .context("CONFIG_JSON.plugin is required")?
        .take();
    let files = request
        .get_mut("files")
        .context("CONFIG_JSON.files is required")?
        .take();

    let package_url = ModuleSpecifier::from_directory_path(package)
        .map_err(|()| anyhow::anyhow!("PACKAGE_ROOT is not an absolute directory"))?;
    let host_files = open_host_files(&files, &mut config)?;
    let root = Context::new();
    let domain = V8CompatibilityDomainId::new("cordis-v8-actor/node-host")?;
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain_with_environment(
            domain.clone(),
            V8EnvironmentProfile::WebT059,
        )?,
    );
    let plugin = ForeignPlugin::new("node-host/entry", executor.clone());
    let run = async {
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(
                domain,
                V8PackageModulePlugin::from_filesystem_package(package_url.to_string())
                    .with_config(config),
            ),
        )?;
        root.spawn(PreparedPlugin::from_input(plugin, definition))
            .await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let disposal = cordis_core::__internal::dispose_fiber_graph(&root).await;
    let shutdown = executor.shutdown().await;
    run?;
    disposal?;
    shutdown?;
    drop(host_files);

    let snapshot = executor.snapshot();
    ensure!(
        snapshot.terminal() == V8ActorTerminal::Closed,
        "actor did not close"
    );
    ensure!(snapshot.live_instances() == 0, "actor retained instances");
    ensure!(
        snapshot.live_context_handles() == 0,
        "actor retained Context handles"
    );
    ensure!(
        snapshot.live_generation_handles() == 0,
        "actor retained generation handles"
    );
    ensure!(
        snapshot.live_isolate_handles() == 0,
        "actor retained isolate handles"
    );
    ensure!(
        snapshot.unjoined_actor_threads() == 0,
        "actor retained its thread"
    );
    ensure!(
        root.runtime_snapshot().fibers().len() == 1,
        "runtime retained Fibers"
    );
    ensure!(
        root.runtime_snapshot().services().is_empty(),
        "runtime retained Services"
    );
    println!("{{\"status\":\"closed\",\"fibers\":1}}");
    std::io::stdout().flush()?;
    if hold_after_shutdown {
        let mut lifecycle = [0_u8; 1];
        while std::io::stdin().read(&mut lifecycle)? != 0 {}
    }
    Ok(())
}

fn open_host_files(
    files: &serde_json::Value,
    plugin_config: &mut serde_json::Value,
) -> Result<Vec<std::fs::File>> {
    let files = files
        .as_object()
        .context("CONFIG_JSON.files must be an object")?;
    let config = plugin_config
        .as_object_mut()
        .context("CONFIG_JSON.plugin must be an object")?;
    let mut opened = Vec::with_capacity(files.len());
    for (key, path) in files {
        ensure!(
            !config.contains_key(key),
            "file key collides with plugin config"
        );
        let path = path.as_str().context("file path must be a string")?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(Path::new(path))?;
        config.insert(key.clone(), file.as_raw_fd().into());
        opened.push(file);
    }
    Ok(opened)
}
