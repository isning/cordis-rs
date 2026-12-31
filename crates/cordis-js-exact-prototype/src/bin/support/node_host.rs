#[cfg(unix)]
use anyhow::{Context as _, Result, ensure};
#[cfg(unix)]
use cordis_core::{Context, Plugin, PreparedPlugin};
#[cfg(unix)]
use cordis_executor::ForeignPlugin;
#[cfg(unix)]
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8CompatibilityDomainOptions,
    V8EnvironmentProfile, V8GuestConfig, V8PackageModulePlugin,
};
#[cfg(unix)]
use deno_core::ModuleSpecifier;
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::io::{Read as _, Write as _};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;

#[cfg(not(unix))]
pub async fn run() -> anyhow::Result<()> {
    anyhow::bail!("cordis-rs-node-host requires Unix file descriptors")
}

#[cfg(unix)]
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
    let executor = Arc::new(V8ActorExecutor::start_compatibility_domain(
        domain.clone(),
        V8CompatibilityDomainOptions::default().with_environment(V8EnvironmentProfile::WebT059),
    )?);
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

#[cfg(unix)]
fn open_host_files(
    files: &serde_json::Value,
    plugin_config: &mut serde_json::Value,
) -> Result<Vec<std::fs::File>> {
    open_host_files_in(Path::new("."), files, plugin_config)
}

#[cfg(unix)]
fn open_host_files_in(
    base_dir: &Path,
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
        let raw_path = Path::new(path.as_str().context("file path must be a string")?);
        let path = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            base_dir.join(raw_path)
        };
        let file_name = path
            .file_name()
            .context("file path must include a terminal filename")?;
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => base_dir,
        };
        let dir = cordis_bundle::safe_fs::open_dir_nofollow(parent)
            .with_context(|| format!("open host file parent `{}`", parent.display()))?;
        let c_name = CString::new(file_name.as_bytes())
            .context("file name must not contain interior NUL bytes")?;
        let mut flags = libc::O_CREAT;
        flags |= libc::O_RDWR;
        flags |= libc::O_NOFOLLOW;
        flags |= libc::O_NONBLOCK;
        flags |= libc::O_CLOEXEC;
        // SAFETY: `dir.as_raw_fd()` is a live open directory descriptor and `c_name` is a
        // valid NUL-terminated leaf filename with no interior NUL bytes.
        let raw_fd = unsafe { libc::openat(dir.as_raw_fd(), c_name.as_ptr(), flags, 0o600) };
        let valid_fd = u32::try_from(raw_fd)
            .map_err(|_| std::io::Error::last_os_error())
            .with_context(|| format!("open host file `{}`", path.display()))?
            as libc::c_int;
        // SAFETY: `openat` returned a non-negative newly allocated descriptor owned solely here.
        let owned = unsafe { OwnedFd::from_raw_fd(valid_fd) };
        let file = std::fs::File::from(owned);
        let metadata = file
            .metadata()
            .with_context(|| format!("stat host file `{}`", path.display()))?;
        ensure!(
            metadata.is_file(),
            "host file `{}` must be a regular file",
            path.display()
        );
        // SAFETY: `file` owns a live descriptor; querying and clearing `O_NONBLOCK` preserves
        // blocking read/write semantics expected by callers after FIFO rejection.
        let current_flags = u32::try_from(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) })
            .map_err(|_| std::io::Error::last_os_error())
            .with_context(|| format!("read fd flags for `{}`", path.display()))?
            as libc::c_int;
        let rc = unsafe {
            libc::fcntl(
                file.as_raw_fd(),
                libc::F_SETFL,
                current_flags & !libc::O_NONBLOCK,
            )
        };
        u32::try_from(rc)
            .map_err(|_| std::io::Error::last_os_error())
            .with_context(|| format!("clear O_NONBLOCK for `{}`", path.display()))?;
        config.insert(key.clone(), file.as_raw_fd().into());
        opened.push(file);
    }
    Ok(opened)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[test]
    fn open_host_files_enforces_nofollow_nonblock_fifo_cloexec_and_blocking_rw() {
        let dir = std::env::temp_dir().join(format!(
            "cordis-node-host-files-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let reg = dir.join("regular.dat");
        let mut cfg = json!({});
        let mut opened =
            open_host_files(&json!({ "fd": reg.to_str().unwrap() }), &mut cfg).unwrap();
        assert_eq!(opened.len(), 1);
        let fd = opened[0].as_raw_fd();
        assert_eq!(cfg["fd"].as_i64(), Some(i64::from(fd)));
        let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_eq!(fl & libc::O_NONBLOCK, 0, "O_NONBLOCK must be cleared");
        let fd_fl = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(fd_fl & libc::FD_CLOEXEC, 0, "FD_CLOEXEC must be set");
        opened[0].write_all(b"ping").unwrap();
        opened[0].seek(SeekFrom::Start(0)).unwrap();
        let mut buf = [0u8; 4];
        opened[0].read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");

        // Relative leaf filename resolves against explicit base directory without mutating cwd.
        let rel_res = open_host_files_in(&dir, &json!({ "rel": "rel.dat" }), &mut json!({}));
        assert!(rel_res.is_ok());

        // Reject symlink leaf (`O_NOFOLLOW`).
        let link = dir.join("sym.dat");
        std::os::unix::fs::symlink(&reg, &link).unwrap();
        assert!(open_host_files(&json!({ "fd": link.to_str().unwrap() }), &mut json!({})).is_err());

        // Reject FIFO without hanging (`O_NONBLOCK` + `is_file()`).
        let fifo = dir.join("pipe.fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(open_host_files(&json!({ "fd": fifo.to_str().unwrap() }), &mut json!({})).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
