//! T067 unchanged official React client bundle carriage over the original Web route.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cordis_core::{Context, FiberHandle, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    DshWebComposition, V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8GuestConfig,
    V8LoaderBuiltinEntry, V8LoaderCatalogEntry, V8ManagedLoaderBridge, V8PackageModulePlugin,
};
use deno_core::ModuleSpecifier;
use futures::future::join_all;
use serde_json::json;
use sha2::{Digest, Sha256};

const INVENTORY: &[u8] = include_bytes!("../../../docs/research/cordis-rs/dsh-web-inventory.json");

fn sha256(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn launch_token_digest(authenticated_url: &str) -> String {
    let token = authenticated_url
        .split_once('?')
        .and_then(|(_, query)| {
            query
                .split('&')
                .find_map(|part| part.strip_prefix("token="))
        })
        .filter(|token| !token.is_empty())
        .expect("official authenticated URL contains a private launch token");
    sha256(token)
}

fn parse_process_start_ticks(stat: &str) -> u64 {
    stat.rsplit_once(") ")
        .expect("Linux process stat command boundary")
        .1
        .split_whitespace()
        .nth(19)
        .expect("Linux process stat starttime field")
        .parse()
        .expect("Linux process starttime is numeric")
}

fn process_start_ticks() -> u64 {
    parse_process_start_ticks(&fs::read_to_string("/proc/self/stat").expect("read process stat"))
}

#[test]
fn launch_credential_identity_excludes_url_authority() {
    assert_eq!(
        launch_token_digest("http://127.0.0.1:4100/?token=private-one"),
        launch_token_digest("https://host.invalid:9200/path?token=private-one&other=value")
    );
    assert_ne!(
        launch_token_digest("http://127.0.0.1:4100/?token=private-one"),
        launch_token_digest("http://127.0.0.1:4100/?token=private-two")
    );
}

#[test]
fn process_generation_parser_handles_command_names_with_spaces() {
    let tail = (1..=19)
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        parse_process_start_ticks(&format!("42 (worker name) S {tail}")),
        19
    );
}

fn owned_loopback_listeners() -> BTreeMap<u64, u16> {
    let owned = fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .filter_map(|target| {
            target
                .to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse::<u64>()
                .ok()
        })
        .collect::<BTreeSet<_>>();
    fs::read_to_string("/proc/net/tcp")
        .unwrap()
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            if fields.get(3).copied() != Some("0A") {
                return None;
            }
            let (address, port) = fields.get(1)?.split_once(':')?;
            let inode = fields.get(9)?.parse::<u64>().ok()?;
            (address == "0100007F" && owned.contains(&inode)).then(|| {
                (
                    inode,
                    u16::from_str_radix(port, 16).expect("kernel TCP port is hex"),
                )
            })
        })
        .collect()
}

fn request(port: u16, method: &str, path: &str) -> Vec<u8> {
    request_to_authority(
        port,
        &format!("127.0.0.1:{port}"),
        method,
        path,
        "Connection: close\r\n",
    )
}

fn request_with_headers(port: u16, method: &str, path: &str, headers: &str) -> Vec<u8> {
    request_to_authority(port, &format!("127.0.0.1:{port}"), method, path, headers)
}

fn request_to_authority(
    port: u16,
    authority: &str,
    method: &str,
    path: &str,
    headers: &str,
) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "{method} /{path} HTTP/1.1\r\nHost: {authority}\r\nAccept-Encoding: identity\r\n{headers}\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    loop {
        let mut chunk = [0_u8; 64 * 1024];
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => response.extend_from_slice(&chunk[..read]),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && !response.is_empty() =>
            {
                break;
            }
            Err(error) => panic!("read HTTP response: {error}"),
        }
    }
    response
}

fn response_parts(response: &[u8]) -> (&[u8], &[u8]) {
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP header terminator");
    (&response[..split], &response[split + 4..])
}

fn decode_chunked(mut body: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::new();
    loop {
        let line = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("chunk size terminator");
        let size = usize::from_str_radix(
            std::str::from_utf8(&body[..line]).expect("ASCII chunk size"),
            16,
        )
        .expect("hex chunk size");
        body = &body[line + 2..];
        if size == 0 {
            break;
        }
        assert!(body.len() >= size + 2, "complete HTTP chunk");
        decoded.extend_from_slice(&body[..size]);
        assert_eq!(&body[size..size + 2], b"\r\n");
        body = &body[size + 2..];
    }
    decoded
}

struct OwnedRuntimeDirectory {
    path: PathBuf,
    owner: PathBuf,
}

impl OwnedRuntimeDirectory {
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for OwnedRuntimeDirectory {
    fn drop(&mut self) {
        if self.path.parent() == Some(self.owner.as_path()) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn runtime_directory() -> OwnedRuntimeDirectory {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock follows Unix epoch")
        .as_nanos();
    let default_owner = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/t067-runtime");
    let owner = std::env::var_os("CORDIS_T067_RUNTIME_ROOT")
        .map(PathBuf::from)
        .unwrap_or(default_owner);
    fs::create_dir_all(&owner).expect("T067 stage browser-profile: create owned root");
    let owner = owner
        .canonicalize()
        .expect("T067 stage browser-profile: canonical owned root");
    let path = owner.join(format!("{}-{nonce}", std::process::id()));
    fs::create_dir_all(&path).expect("T067 stage browser-profile: create runtime directory");
    let path = path
        .canonicalize()
        .expect("T067 stage browser-profile: canonical runtime directory");
    assert_eq!(path.parent(), Some(owner.as_path()));
    OwnedRuntimeDirectory { path, owner }
}

#[cfg(unix)]
fn signal_owned_process_group(pid: u32, signal: libc::c_int) -> Result<(), std::io::Error> {
    // The child is spawned as the leader of a new process group, so the
    // negative PID cannot select an unrelated process group.
    let result = unsafe { libc::kill(-(pid as libc::pid_t), signal) };
    if result == 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[cfg(unix)]
fn process_is_live(pid: u32) -> bool {
    // Signal zero performs observation only; it does not mutate the process.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn process_group_is_live(pgid: u32) -> bool {
    // The PGID is the exact PID returned for the child created with
    // process_group(0); signal zero performs observation only.
    let result = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn wait_for_owned_process_group_empty(pgid: u32, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while process_group_is_live(pgid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    !process_group_is_live(pgid)
}

fn wait_for_owned_child(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<bool, String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if child
            .try_wait()
            .map_err(|error| format!("read owned child status: {error}"))?
            .is_some()
        {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn run_owned_process(
    mut command: Command,
    timeout: Duration,
    capture_output: bool,
    ready_marker: Option<&Path>,
) -> Result<Output, String> {
    command.process_group(0);
    if capture_output {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn owned process: {error}"))?;
    let mut stdout = capture_output.then(|| {
        let mut stdout = child.stdout.take().expect("piped stdout");
        std::thread::spawn(move || {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).map(|_| output)
        })
    });
    let mut stderr = capture_output.then(|| {
        let mut stderr = child.stderr.take().expect("piped stderr");
        std::thread::spawn(move || {
            let mut output = Vec::new();
            stderr.read_to_end(&mut output).map(|_| output)
        })
    });
    let pid = child.id();
    if let Some(marker) = ready_marker {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !marker.is_file() && std::time::Instant::now() < deadline {
            if child
                .try_wait()
                .map_err(|error| format!("check process readiness: {error}"))?
                .is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if wait_for_owned_child(&mut child, timeout)? {
        let orphaned_group = process_group_is_live(pid);
        if orphaned_group {
            signal_owned_process_group(pid, libc::SIGTERM)
                .map_err(|error| format!("SIGTERM orphaned owned process group {pid}: {error}"))?;
            if !wait_for_owned_process_group_empty(pid, Duration::from_secs(5)) {
                signal_owned_process_group(pid, libc::SIGKILL).map_err(|error| {
                    format!("SIGKILL orphaned owned process group {pid}: {error}")
                })?;
                if !wait_for_owned_process_group_empty(pid, Duration::from_secs(5)) {
                    return Err(format!(
                        "owned process group {pid} retained members after leader exit and SIGKILL"
                    ));
                }
            }
        }
        let status = child
            .wait()
            .map_err(|error| format!("join owned process: {error}"))?;
        let output = Output {
            status,
            stdout: stdout
                .take()
                .map(|reader| {
                    reader
                        .join()
                        .expect("join stdout reader")
                        .expect("read stdout")
                })
                .unwrap_or_default(),
            stderr: stderr
                .take()
                .map(|reader| {
                    reader
                        .join()
                        .expect("join stderr reader")
                        .expect("read stderr")
                })
                .unwrap_or_default(),
        };
        return Ok(output);
    }

    signal_owned_process_group(pid, libc::SIGTERM)
        .map_err(|error| format!("SIGTERM owned process group {pid}: {error}"))?;
    let leader_exited_after_term = wait_for_owned_child(&mut child, Duration::from_secs(5))?;
    if !leader_exited_after_term || process_group_is_live(pid) {
        signal_owned_process_group(pid, libc::SIGKILL)
            .map_err(|error| format!("SIGKILL owned process group {pid}: {error}"))?;
        if !leader_exited_after_term && !wait_for_owned_child(&mut child, Duration::from_secs(5))? {
            return Err(format!(
                "owned process group {pid} leader remained live after SIGKILL"
            ));
        }
    }
    if !wait_for_owned_process_group_empty(pid, Duration::from_secs(5)) {
        return Err(format!(
            "owned process group {pid} retained members after SIGKILL"
        ));
    }
    let status = child
        .wait()
        .map_err(|error| format!("join timed-out owned process: {error}"))?;
    let output = Output {
        status,
        stdout: stdout
            .take()
            .map(|reader| {
                reader
                    .join()
                    .expect("join stdout reader")
                    .expect("read stdout")
            })
            .unwrap_or_default(),
        stderr: stderr
            .take()
            .map(|reader| {
                reader
                    .join()
                    .expect("join stderr reader")
                    .expect("read stderr")
            })
            .unwrap_or_default(),
    };
    Err(format!(
        "owned process group {pid} timed out and was reaped; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    ))
}

fn run_settings_browser(
    mut command: Command,
    result_file: &Path,
    timeout: Duration,
) -> Result<Output, String> {
    command
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn owned Settings browser: {error}"))?;
    let pid = child.id();
    let deadline = std::time::Instant::now() + timeout;
    while !result_file.exists() && std::time::Instant::now() < deadline {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("poll owned Settings browser: {error}"))?
        {
            return Err(format!(
                "owned Settings browser exited before evidence with {status}"
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !result_file.exists() {
        signal_owned_process_group(pid, libc::SIGTERM)
            .map_err(|error| format!("SIGTERM timed-out Settings browser {pid}: {error}"))?;
        return Err(format!(
            "owned Settings browser {pid} timed out before evidence"
        ));
    }
    if process_group_is_live(pid) {
        signal_owned_process_group(pid, libc::SIGTERM)
            .map_err(|error| format!("SIGTERM completed Settings browser {pid}: {error}"))?;
        if !wait_for_owned_process_group_empty(pid, Duration::from_secs(5)) {
            signal_owned_process_group(pid, libc::SIGKILL)
                .map_err(|error| format!("SIGKILL completed Settings browser {pid}: {error}"))?;
        }
    }
    let status = child
        .wait()
        .map_err(|error| format!("join completed Settings browser: {error}"))?;
    Ok(Output {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    })
}

#[test]
fn owned_runtime_directory_cleans_success_error_and_unwind() {
    let success = runtime_directory();
    let success_path = success.path().to_path_buf();
    drop(success);
    assert!(!success_path.exists());

    let error_path = std::cell::RefCell::new(None);
    let result = (|| -> Result<(), &'static str> {
        let runtime = runtime_directory();
        error_path.replace(Some(runtime.path().to_path_buf()));
        Err("controlled error")
    })();
    assert_eq!(result, Err("controlled error"));
    assert!(!error_path.into_inner().unwrap().exists());

    let unwind_path = std::cell::RefCell::new(None);
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let runtime = runtime_directory();
        unwind_path.replace(Some(runtime.path().to_path_buf()));
        panic!("controlled unwind");
    }));
    assert!(unwind.is_err());
    assert!(!unwind_path.into_inner().unwrap().exists());
}

async fn spawn_package(
    root: &Context,
    executor: &Arc<V8ActorExecutor>,
    domain: &V8CompatibilityDomainId,
    name: &str,
    package: PathBuf,
    config: serde_json::Value,
) -> FiberHandle {
    let package_url = ModuleSpecifier::from_directory_path(package)
        .expect("T067 stage observer-resolution: package path");
    let plugin = ForeignPlugin::new(name, executor.clone());
    let definition = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(
            domain.clone(),
            V8PackageModulePlugin::from_filesystem_package(package_url.to_string())
                .with_config(config),
        ),
    )
    .expect("T067 stage observer-prepare");
    root.spawn(PreparedPlugin::from_input(plugin, definition))
        .await
        .expect("T067 stage observer-activate")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires the unchanged pinned DSH checkout"]
async fn unchanged_web_profile_serves_the_original_client_bundles() {
    run_unchanged_web_profile().await;
}

async fn restart_stage_composition(
    executor: &V8ActorExecutor,
    load: &cordis_loader::ManagedLoad,
    catalog: &cordis_package::PreparedTargetCatalog,
    restart_id: &cordis_loader::EntryId,
    ids: &BTreeMap<String, (cordis_loader::EntryId, cordis_loader::PluginEntry)>,
    packages: &BTreeMap<String, String>,
    inventory: &[u8],
) -> serde_json::Value {
    let old = load.entry(restart_id).expect("T082 old managed occurrence");
    let old_fiber = old.fiber_id().expect("T082 old Fiber identity");
    let (old_instance, old_generation) = executor.routed_generation(&old_fiber).unwrap();
    let event_boundary = executor.snapshot().events().len();
    let replacement = tokio::time::timeout(Duration::from_secs(30), old.restart(catalog))
        .await
        .expect("T082 managed restart timed out")
        .expect("T082 managed restart");
    let new_fiber = replacement
        .fiber_id()
        .expect("T082 replacement Fiber identity");
    assert_eq!(old_fiber, new_fiber, "normal restart replaced the Fiber");
    assert!(
        old.state().is_none(),
        "old managed occurrence remained usable"
    );
    assert_eq!(replacement.state(), Some(FiberState::Active));
    assert!(old_generation.validate().is_err());
    let (new_instance, new_generation) = executor.routed_generation(&new_fiber).unwrap();
    assert!(new_generation.validate().is_ok());
    assert_ne!(old_instance, new_instance);
    let events = executor.snapshot().events()[event_boundary..].to_vec();
    let closed = events
        .iter()
        .filter(|event| {
            event.phase() == cordis_js_exact_prototype::V8ActorPhase::InstanceClosed
                && event.instance() == Some(old_instance)
        })
        .count();
    let allocated = events
        .iter()
        .filter(|event| {
            event.phase() == cordis_js_exact_prototype::V8ActorPhase::InstanceAllocated
                && event.instance() == Some(new_instance)
        })
        .count();
    assert_eq!(closed, 1);
    assert_eq!(allocated, 1);
    let mut rows = Vec::with_capacity(ids.len());
    for (name, (id, _entry)) in ids {
        let startup = load
            .startup()
            .iter()
            .find(|startup| startup.id() == id)
            .unwrap_or_else(|| panic!("T082 startup evidence omitted row {name}"));
        let (state, phase, diagnostic) = match startup.state() {
            cordis_loader::ManagedStartupState::Active => {
                let current = load
                    .entry(id)
                    .and_then(|entry| entry.state())
                    .unwrap_or_else(|| panic!("T082 active row {name} lost its occurrence"));
                assert_eq!(
                    current,
                    FiberState::Active,
                    "T082 active row {name} did not remain active"
                );
                ("active", "lifecycle-settlement", serde_json::Value::Null)
            }
            cordis_loader::ManagedStartupState::Disabled => (
                "pending",
                "composition-enablement",
                json!("Loader occurrence is explicitly disabled"),
            ),
            cordis_loader::ManagedStartupState::Pruned => (
                "pending",
                "composition-enablement",
                json!("Loader occurrence is pruned by disabled ancestry"),
            ),
            cordis_loader::ManagedStartupState::Failed { diagnostic } => {
                ("failed", "loader-admission", json!(diagnostic))
            }
            cordis_loader::ManagedStartupState::Group => {
                panic!("T082 package row {name} was classified as a structural group")
            }
            _ => panic!("T082 package row {name} has an unknown startup classification"),
        };
        rows.push(json!({
            "id": name,
            "package": packages.get(name).expect("T082 row package identity"),
            "state": state,
            "phase": phase,
            "diagnostic": diagnostic,
        }));
    }
    let inventory: serde_json::Value = serde_json::from_slice(inventory).unwrap();
    let order: BTreeMap<_, _> = inventory["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["id"].as_str().unwrap(),
                entry["order"].as_u64().unwrap(),
            )
        })
        .collect();
    rows.sort_by_key(|row| order[row["id"].as_str().unwrap()]);
    assert_eq!(rows.len(), 200);
    let active = rows.iter().filter(|row| row["state"] == "active").count();
    let pending = rows.iter().filter(|row| row["state"] == "pending").count();
    let failed = rows.iter().filter(|row| row["state"] == "failed").count();
    json!({
        "schemaVersion": 1,
        "stage": "dsh-feature-gate-composition",
        "rows": rows,
        "counts": { "rows": 200, "active": active, "pending": pending, "failed": failed },
        "restart": {
            "row": "ui-brand-official",
            "fiberIdentityContinuous": old_fiber == new_fiber,
            "oldGenerationProbesWithdrawn": 1,
            "oldRoutedInstanceId": old_instance,
            "newGenerationProbesUsable": 1,
            "newRoutedInstanceId": new_instance,
            "closedInstanceIds": [old_instance],
            "allocatedInstanceIds": [new_instance],
        },
    })
}

async fn finish_graph(
    root: &Context,
    executor: &V8ActorExecutor,
    managed: Option<cordis_loader::ManagedLoad>,
    listener_inode: u64,
    port: u16,
    stage_composition: Option<serde_json::Value>,
) -> cordis_js_exact_prototype::V8ActorSnapshot {
    eprintln!("DSH acceptance terminal: core-dispose begin");
    match tokio::time::timeout(Duration::from_secs(30), root.dispose_fiber_graph()).await {
        Ok(result) => result.unwrap(),
        Err(_) => {
            let remaining = root
                .runtime_snapshot()
                .fibers()
                .iter()
                .filter(|fiber| fiber.state() != FiberState::Disposed)
                .map(|fiber| format!("{}:{:?}", fiber.name(), fiber.state()))
                .collect::<Vec<_>>();
            panic!("DSH Fiber graph disposal timed out: {remaining:?}");
        }
    }
    eprintln!("DSH acceptance terminal: core-dispose complete");
    if let Some(managed) = managed {
        eprintln!("DSH acceptance terminal: managed-dispose begin");
        managed.dispose().await.unwrap();
        eprintln!("DSH acceptance terminal: managed-dispose complete");
    }
    eprintln!("DSH acceptance terminal: actor-shutdown begin");
    executor.shutdown().await.unwrap();
    eprintln!("DSH acceptance terminal: actor-shutdown complete");
    assert!(!owned_loopback_listeners().contains_key(&listener_inode));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert!(root.runtime_snapshot().services().is_empty());
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_domains(), 0);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_context_handles(), 0);
    assert_eq!(terminal.live_generation_handles(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
    if let Some(mut stage) = stage_composition {
        let receipt = std::env::var_os("CORDIS_T082_COMPOSITION_RECEIPT")
            .expect("CORDIS_T082_COMPOSITION_RECEIPT");
        stage["shutdown"] = json!({
            "coreFibers": root.runtime_snapshot().fibers().len(),
            "coreServices": root.runtime_snapshot().services().len(),
            "actor": {
                "domains": terminal.live_domains(),
                "instances": terminal.live_instances(),
                "contextHandles": terminal.live_context_handles(),
                "generationHandles": terminal.live_generation_handles(),
                "isolateHandles": terminal.live_isolate_handles(),
                "unjoinedThreads": terminal.unjoined_actor_threads(),
            },
            "preDropDomainLedger": terminal.terminal_domain_ledger(),
            "cleanupError": terminal.terminal_cleanup_error(),
        });
        fs::write(receipt, serde_json::to_vec_pretty(&stage).unwrap())
            .expect("write T082 composition receipt");
    }
    terminal
}

pub async fn run_unchanged_web_profile() {
    let verify_stage = std::env::var_os("CORDIS_T082_STAGE").is_some();
    let verify_event_reconnect = std::env::var_os("CORDIS_T070_EVENT_RECONNECT").is_some();
    let verify_settings_read = std::env::var_os("CORDIS_T071_SETTINGS_READ").is_some();
    let verify_loader_activation = std::env::var_os("CORDIS_T121_LOADER_ACTIVATION").is_some();
    let verify_stream_reply = std::env::var_os("CORDIS_T076_STREAM_REPLY").is_some();
    let verify_session_reply =
        std::env::var_os("CORDIS_T074_SESSIONS").is_some() || verify_stream_reply || verify_stage;
    let verify_prompt_receipt = std::env::var_os("CORDIS_T075_PROMPT_RECEIPT").is_some();
    let verify_file_transfer = std::env::var_os("CORDIS_T078_FILE_TRANSFER").is_some();
    let verify_plugin_lazy = std::env::var_os("CORDIS_T080_PLUGIN_LAZY").is_some();
    let verify_interaction = std::env::var_os("CORDIS_T081_INTERACTION").is_some();
    let verify_terminal_shell =
        std::env::var_os("CORDIS_T079_TERMINAL_SHELL").is_some() || verify_plugin_lazy;
    let verify_workspace_files =
        std::env::var_os("CORDIS_T077_WORKSPACE_FILES").is_some() || verify_file_transfer;
    let verify_sessions = verify_session_reply
        || verify_prompt_receipt
        || verify_workspace_files
        || verify_terminal_shell
        || verify_interaction;
    let restart_phase = std::env::var("CORDIS_T073_RESTART_PHASE").ok();
    let verify_host_restart = restart_phase.is_some();
    let restart_read = restart_phase.as_deref() == Some("read");
    let verify_settings_mutate =
        std::env::var_os("CORDIS_T072_SETTINGS_MUTATE").is_some() || verify_host_restart;
    let settings_mutation_expected = verify_settings_mutate && !restart_read;
    let verify_settings = verify_settings_read || verify_settings_mutate;
    let verify_profile = verify_settings || verify_sessions;
    let verify_managed =
        verify_settings || verify_sessions || verify_loader_activation || verify_stage;
    let runtime = runtime_directory();
    if verify_workspace_files || verify_terminal_shell {
        let default_workspace = runtime.path().join("deepseek-harness/default-workspace");
        fs::create_dir_all(&default_workspace)
            .expect("managed browser stage fixture: create default workspace");
        let workspace = default_workspace.join("t077-workspace");
        if verify_workspace_files {
            fs::create_dir_all(&workspace).expect("T077 stage fixture: create workspace directory");
            fs::write(
                workspace.join("hello.txt"),
                b"T077 workspace text\nsecond line\n",
            )
            .expect("T077 stage fixture: write text file");
            fs::write(workspace.join("binary.bin"), b"T077\0binary\xff")
                .expect("T077 stage fixture: write unreadable text file");
            if verify_file_transfer {
                fs::write(
                    runtime.path().join("t078-upload.bin"),
                    b"T078\0upload\xff\x80",
                )
                .expect("T078 stage fixture: write upload source");
                fs::create_dir_all(runtime.path().join("t078-downloads"))
                    .expect("T078 stage fixture: create download directory");
            }
        }
    }
    let upstream =
        PathBuf::from(std::env::var_os("CORDIS_T067_DSH_ROOT").expect("CORDIS_T067_DSH_ROOT"));
    let restart_receipt = std::env::var_os("CORDIS_T073_RECEIPT").map(PathBuf::from);
    let previous_restart = restart_read.then(|| {
        let receipt = restart_receipt
            .as_ref()
            .expect("CORDIS_T073_RECEIPT for restart read phase");
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(receipt).expect("T073 first Host terminal receipt"))
                .expect("T073 terminal receipt JSON");
        let old_port = value["listenerPort"]
            .as_u64()
            .expect("T073 old listener port") as u16;
        assert!(
            TcpStream::connect(("127.0.0.1", old_port)).is_err(),
            "T073 old Host listener must be closed before fresh Host startup"
        );
        assert_eq!(value["terminal"]["liveInstances"], 0);
        assert_eq!(value["terminal"]["liveContextHandles"], 0);
        assert_eq!(value["terminal"]["liveGenerationHandles"], 0);
        assert_eq!(value["terminal"]["liveIsolateHandles"], 0);
        assert_eq!(value["terminal"]["unjoinedActorThreads"], 0);
        assert_eq!(value["runtime"]["fibers"], 1);
        assert_eq!(value["runtime"]["services"], 0);
        value
    });
    let settings_profile_dir = verify_profile.then(|| {
        std::env::var_os("CORDIS_T073_PROFILE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime.path().join("profile"))
    });
    let restart_composed_rows = restart_read.then(|| {
        let profile_dir = settings_profile_dir.as_ref().unwrap();
        let node = std::env::var_os("CORDIS_T067_NODE").unwrap_or_else(|| "node".into());
        let app_boot = deno_core::ModuleSpecifier::from_file_path(
            upstream.join("packages/boot/app-boot/lib/index.js"),
        )
        .expect("T073 app-boot entry URL");
        let compose = Command::new(node)
            .arg("--input-type=module")
            .arg("-e")
            .arg(format!(
                "import {{composeEntries,loadProfileDirectory}} from {}; const loaded=loadProfileDirectory('dsh',process.argv[1],process.argv[2]); process.stdout.write(JSON.stringify(composeEntries([...loaded.layers.map(layer=>layer.patches),loaded.patches])));",
                serde_json::to_string(app_boot.as_str()).unwrap(),
            ))
            .arg(profile_dir)
            .arg(upstream.join("package.json"))
            .output()
            .expect("T073 fresh official profile composition process");
        assert!(
            compose.status.success(),
            "T073 official profile composition failed: {}",
            String::from_utf8_lossy(&compose.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&compose.stdout)
            .expect("T073 composed profile rows")
    });
    let domain = V8CompatibilityDomainId::new("acceptance/t067-static-client").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_dsh_host_domain(
            domain.clone(),
            [(
                "@deepseek-ai/cordis".to_owned(),
                "cordis:host".parse().unwrap(),
            )]
            .into_iter()
            .collect(),
            &upstream,
        )
        .unwrap(),
    );
    let stage_inventory = verify_stage
        .then(|| fs::read(std::env::var_os("CORDIS_T082_VERIFIED_INVENTORY").unwrap()).unwrap());
    let source_inventory = stage_inventory.as_deref().unwrap_or(INVENTORY);
    let stage_authority = verify_stage.then(|| {
        let report = fs::read(std::env::var_os("CORDIS_T082_VERIFIED_REPORT").unwrap()).unwrap();
        let inventory: serde_json::Value = serde_json::from_slice(source_inventory).unwrap();
        json!({
            "inventorySha256": inventory["inventorySha256"],
            "inventoryAuthority": std::env::var("CORDIS_DSH_INVENTORY_AUTHORITY")
                .unwrap_or_else(|_| "historical".into()),
            "outputSha256": format!("{:x}", Sha256::digest(source_inventory)),
            "artifactSha256": std::env::var("CORDIS_T082_ARTIFACT_SHA256").unwrap(),
            "reportSha256": format!("{:x}", Sha256::digest(report)),
        })
    });
    let profile_inventory;
    let inventory = if verify_settings || verify_sessions {
        let mut inventory: serde_json::Value = serde_json::from_slice(source_inventory).unwrap();
        if verify_settings || verify_sessions {
            for id in ["config-editor", "settings"] {
                let entry = inventory["entries"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|entry| entry["id"] == id)
                    .expect("T071 profile contains the official Settings host occurrence");
                entry["enablement"] = json!("enabled");
                entry["disabled"] = json!(false);
            }
        }
        if let Some(rows) = &restart_composed_rows {
            let configs = rows
                .as_array()
                .expect("T073 composed profile root")
                .iter()
                .filter_map(|row| Some((row["id"].as_str()?, row.get("config")?.clone())))
                .collect::<BTreeMap<_, _>>();
            for entry in inventory["entries"].as_array_mut().unwrap() {
                if let Some(config) = entry["id"].as_str().and_then(|id| configs.get(id)) {
                    entry["config"] = config.clone();
                }
            }
        }
        let entry = inventory["entries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["id"] == "ui-settings-general")
            .expect("T071 profile contains the official General settings occurrence");
        entry["config"] = json!({ "welcomeNoticeVersion": "2026-09-28.1" });
        if verify_sessions {
            let entry = inventory["entries"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|entry| entry["id"] == "agent-default-model")
                .expect("T074 profile contains the official default-model occurrence");
            entry["config"] = json!({ "provider": "t074", "model": "t074" });
        }
        if verify_workspace_files || verify_terminal_shell {
            for (id, config) in [
                (
                    "working-directory",
                    json!({ "defaultDirectory": runtime.path() }),
                ),
                (
                    "sandbox-policy",
                    json!({ "mode": "workspace-write", "workspaceRoot": runtime.path() }),
                ),
                (
                    "workspace-controller",
                    json!({ "documentsDirectory": runtime.path() }),
                ),
                (
                    "terminal-controller",
                    json!({
                        "shell": { "path": "bash", "name": "bash", "args": ["--noprofile", "--norc"] },
                        "shellCandidates": ["bash"],
                    }),
                ),
            ] {
                let entry = inventory["entries"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|entry| entry["id"] == id)
                    .unwrap_or_else(|| panic!("T077 profile contains {id}"));
                entry["config"] = config;
            }
            if verify_file_transfer {
                let entry = inventory["entries"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|entry| entry["id"] == "attachment-local")
                    .expect("T078 profile contains attachment-local");
                entry["config"] = json!({ "dshHome": runtime.path() });
            }
        }
        profile_inventory = serde_json::to_vec(&inventory).unwrap();
        profile_inventory.as_slice()
    } else {
        source_inventory
    };
    let composition =
        DshWebComposition::prepare(&upstream, inventory, domain.clone(), executor.clone()).unwrap();
    let stage_packages = verify_stage.then(|| {
        composition
            .rows()
            .iter()
            .map(|row| (row.id().to_owned(), row.package().to_owned()))
            .collect::<BTreeMap<_, _>>()
    });
    if verify_workspace_files {
        assert_eq!(
            composition
                .rows()
                .iter()
                .find(|row| row.id() == "workspace-controller")
                .and_then(|row| row.config())
                .and_then(|config| config["documentsDirectory"].as_str()),
            runtime.path().to_str(),
            "T077 workspace-controller must receive the fixture documents directory",
        );
    }
    let root = Context::new();
    let base_url = deno_core::ModuleSpecifier::from_file_path(
        upstream.join("packages/bundle/web-app/package.json"),
    )
    .expect("DSH Web bundle manifest path")
    .to_string();
    let loader_entries = composition
        .rows()
        .iter()
        .map(|row| {
            let module_url =
                deno_core::ModuleSpecifier::from_file_path(upstream.join(row.entrypoint()))
                    .expect("DSH module path")
                    .to_string();
            V8LoaderCatalogEntry::new(row.module(), &base_url, module_url)
                .with_id(row.id())
                .with_disabled(row.disabled().clone())
        })
        .collect();
    let mut environment = serde_json::Map::new();
    if verify_profile {
        let profile_dir = settings_profile_dir.as_ref().unwrap();
        fs::create_dir_all(&profile_dir).expect("T071 stage profile: create directory");
        let profile_rows = if verify_settings || verify_sessions {
            let theme = composition
                .rows()
                .iter()
                .find(|row| row.id() == "ui-theme")
                .expect("T072 ui-theme row");
            let mut row = json!({
                "id": theme.id(),
                "name": theme.module(),
            });
            if let Some(config) = theme.config() {
                row["config"] = config.clone();
            }
            let welcome = composition
                .rows()
                .iter()
                .find(|row| row.id() == "ui-settings-general")
                .expect("T072 ui-settings-general row");
            let mut rows = vec![
                row,
                json!({
                    "id": welcome.id(),
                    "name": welcome.module(),
                    "config": { "welcomeNoticeVersion": "2026-09-28.1" },
                }),
            ];
            if verify_settings_mutate {
                let jobs = composition
                    .rows()
                    .iter()
                    .find(|row| row.id() == "jobs")
                    .expect("T072 jobs row");
                rows.push(json!({
                    "id": jobs.id(),
                    "name": jobs.module(),
                    "config": jobs.config().cloned().unwrap_or_else(|| json!({})),
                }));
            }
            serde_json::Value::Array(rows)
        } else {
            json!([])
        };
        if restart_read {
            for name in ["package.json", "profile.yml", "cordis.patch.yml"] {
                assert!(
                    profile_dir.join(name).is_file(),
                    "T073 persisted profile is missing {name}"
                );
            }
        } else {
            fs::write(
                profile_dir.join("package.json"),
                b"{\"name\":\"t071-profile\",\"private\":true,\"dsh\":{\"profile\":{\"bundles\":[]}}}\n",
            )
            .expect("T071 stage profile: write manifest");
            fs::write(
                profile_dir.join("cordis.patch.yml"),
                serde_json::to_vec_pretty(&if verify_settings_mutate {
                    json!([{ "insert": profile_rows.clone() }])
                } else {
                    json!([])
                })
                .expect("Settings profile patch JSON"),
            )
            .expect("T071 stage profile: write patch");
            fs::write(
                profile_dir.join("profile.yml"),
                serde_json::to_vec_pretty(&profile_rows).expect("T072 root composition JSON"),
            )
            .expect("T072 stage profile: write root composition");
        }
        environment.insert(
            "profileContext".to_owned(),
            json!({
                "name": "t071",
                "dir": profile_dir,
                "patchPath": profile_dir.join("cordis.patch.yml"),
                "installAnchor": upstream.join("package.json"),
                "cwd": runtime.path(),
                "home": runtime.path(),
                "startedBundles": [],
                "overlays": [],
                "telemetryDisabledEnv": false,
            }),
        );
    }
    let settings_mount_path = verify_profile.then(|| {
        if let Some(rows) = &restart_composed_rows {
            let path = runtime.path().join("t073-composed-profile.yml");
            fs::write(
                &path,
                serde_json::to_vec_pretty(rows).expect("T073 composed profile JSON"),
            )
            .expect("T073 write composed profile mount");
            path
        } else {
            settings_profile_dir.as_ref().unwrap().join("profile.yml")
        }
    });
    let managed_bridge = V8ManagedLoaderBridge::default();
    let loader_plugin = ForeignPlugin::new("environment/loader-catalog", executor.clone());
    let loader_definition = Plugin::prepare(
        &loader_plugin,
        if verify_managed {
            let loader_module = deno_core::ModuleSpecifier::from_file_path(
                upstream.join("vendor/loader/lib/index.js"),
            )
            .expect("official Loader module path")
            .to_string();
            V8GuestConfig::managed_loader_catalog_provider_with_builtins(
                domain.clone(),
                loader_entries,
                environment,
                managed_bridge.clone(),
                vec![V8LoaderBuiltinEntry::new(
                    "group",
                    loader_module.clone(),
                    "Group",
                )],
            )
        } else {
            V8GuestConfig::loader_catalog_provider_with_environment(
                domain.clone(),
                loader_entries,
                environment,
            )
        },
    )
    .unwrap();
    let loader = root
        .spawn(PreparedPlugin::from_input(loader_plugin, loader_definition))
        .await
        .unwrap();
    let cmdline_plugin = ForeignPlugin::new("environment/cmdline", executor.clone());
    let cmdline_definition = Plugin::prepare(
        &cmdline_plugin,
        V8GuestConfig::cmdline_provider(
            domain.clone(),
            vec![
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                "0".into(),
                "--no-open".into(),
            ],
        ),
    )
    .unwrap();
    let cmdline = root
        .spawn(PreparedPlugin::from_input(
            cmdline_plugin,
            cmdline_definition,
        ))
        .await
        .unwrap();
    assert_eq!(loader.state(), FiberState::Active);
    assert_eq!(cmdline.state(), FiberState::Active);

    if verify_settings || verify_sessions {
        let activation = executor
            .call_service_json(&loader, "loader", "activateEnvironment")
            .await
            .expect("T072 stage profile: publish profile context before managed load");
        assert_eq!(activation["activated"], json!(["profileContext"]));
    }

    // Check the parked actor before loading client-hmr, whose artifact-watch
    // interval legitimately wakes the Node loop even with no Host commands.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let idle_wakes = executor.snapshot().node_event_loop_wakes();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        executor.snapshot().node_event_loop_wakes(),
        idle_wakes,
        "command-idle Node runtime must wait on readiness rather than poll"
    );

    let before = owned_loopback_listeners();
    let mut admitted = Vec::<(String, FiberHandle)>::new();
    let mut managed = None;
    let mut managed_ids = None;
    let mut managed_theme_fiber_id = None;
    let mut stage_restart = None;
    if verify_managed {
        let effective_disabled = executor
            .call_service_json(&loader, "loader", "effectiveDisabled")
            .await
            .expect("managed Loader evaluates row disabled state in its own Context");
        let effective_disabled =
            serde_json::from_value::<BTreeMap<String, bool>>(effective_disabled)
                .expect("Loader effective disabled map");
        if verify_sessions {
            assert_eq!(
                effective_disabled.get("plugin-manager"),
                Some(&false),
                "T074 profileContext must enable the original plugin-manager row",
            );
        }
        let (plan, catalog, ids) = composition
            .into_managed_plan(&effective_disabled)
            .expect("T072 managed plan");
        let load =
            tokio::time::timeout(Duration::from_secs(60), plan.load_managed(&root, &catalog))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "T124 managed graph admission timed out before handoff: {:?}",
                        executor.snapshot()
                    )
                });
        for startup in load.startup() {
            assert!(
                !matches!(
                    startup.state(),
                    cordis_loader::ManagedStartupState::Failed { .. }
                ),
                "T072 managed startup failure for {:?}: {:?}",
                ids.iter()
                    .find_map(|(key, (id, _))| (id == startup.id()).then_some(key)),
                startup.state(),
            );
        }
        managed_bridge.bind(load.clone(), catalog.clone(), ids.clone());
        if verify_stage {
            let restart_id = &ids
                .get("ui-brand-official")
                .expect("T082 official brand occurrence")
                .0;
            stage_restart = Some((
                load.clone(),
                catalog.clone(),
                restart_id.clone(),
                ids.clone(),
                stage_packages.clone().unwrap(),
            ));
        }
        if verify_loader_activation {
            let (preset_id, _) = ids
                .get("preset-standard")
                .expect("T121 standard preset occurrence identity");
            let preset = load
                .entry(preset_id)
                .expect("T121 standard preset retained by managed Loader");
            tokio::time::timeout(Duration::from_secs(60), async {
                while !matches!(
                    preset.state(),
                    Some(FiberState::Active | FiberState::Failed)
                ) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "T121 standard preset activation timed out: {:?}; diagnostics: {:?}",
                    ids.iter()
                        .map(|(name, (id, _))| {
                            (name, load.entry(id).and_then(|entry| entry.state()))
                        })
                        .filter(|(_, state)| *state != Some(FiberState::Active))
                        .collect::<Vec<_>>(),
                    executor.snapshot().host_diagnostics(),
                )
            });
            assert_eq!(
                preset.state(),
                Some(FiberState::Active),
                "T121 standard preset must finish its official async-generator init Effect",
            );
            let preset = executor
                .call_service_json_with_args(
                    &loader,
                    "agentPresets",
                    "readDocument",
                    vec![json!("standard")],
                )
                .await
                .expect("T121 official preset registry reads standard");
            assert_eq!(preset["agentPreset"], "standard");
            assert!(
                preset["content"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            );

            root.dispose_fiber_graph().await.unwrap();
            load.dispose().await.unwrap();
            executor.shutdown().await.unwrap();
            assert_eq!(owned_loopback_listeners(), before);
            assert_eq!(root.runtime_snapshot().fibers().len(), 1);
            assert!(root.runtime_snapshot().services().is_empty());
            let terminal = executor.snapshot();
            assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
            assert_eq!(terminal.live_instances(), 0);
            assert_eq!(terminal.live_context_handles(), 0);
            assert_eq!(terminal.live_generation_handles(), 0);
            assert_eq!(terminal.live_isolate_handles(), 0);
            assert_eq!(terminal.unjoined_actor_threads(), 0);
            return;
        }
        if verify_settings_mutate {
            let (theme_id, _) = ids.get("ui-theme").expect("T072 managed ui-theme identity");
            managed_theme_fiber_id = load
                .entry(theme_id)
                .expect("T072 managed ui-theme occurrence")
                .fiber_id();
        }
        if verify_settings || verify_sessions {
            let mount = spawn_package(
                &root,
                &executor,
                &domain,
                "t072/profile-mount",
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("fixtures/scenarios/t072-profile-mount"),
                json!({
                    "path": settings_mount_path.as_ref().unwrap(),
                    "module": deno_core::ModuleSpecifier::from_file_path(upstream.join("packages/boot/app-boot/lib/index.js")).unwrap().to_string(),
                    "moduleBaseUrl": upstream.join("package.json").to_string_lossy(),
                    "probeEntryId": verify_settings_mutate.then_some("ui-theme"),
                }),
            )
            .await;
            mount
                .ready()
                .await
                .expect("T072 managed root Include mount");
            assert_eq!(mount.state(), FiberState::Active);
            admitted.push(("t072-profile-mount".to_owned(), mount));
        }
        if verify_sessions {
            let mock = spawn_package(
                &root,
                &executor,
                &domain,
                "t074/mock-model",
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("fixtures/scenarios/t074-mock-model"),
                json!({
                    "llmModule": deno_core::ModuleSpecifier::from_file_path(
                        upstream.join("packages/llm/llm/lib/index.js")
                    ).unwrap().to_string(),
                    "failAfterAccept": verify_prompt_receipt,
                    "scriptedTool": verify_interaction.then(|| json!({
                        "name": "ask_user_question",
                        "callId": "t081-question",
                        "arguments": {
                            "questions": [{
                                "id": "confirm",
                                "header": "T081",
                                "question": "Continue with T081?",
                                "options": [{ "label": "Proceed", "description": "Settle the original interaction." }],
                            }],
                        },
                    })),
                }),
            )
            .await;
            mock.ready()
                .await
                .expect("T074 mock model adapter activation");
            assert_eq!(mock.state(), FiberState::Active);
            admitted.push(("t074-mock-model".to_owned(), mock));
            let preset = executor
                .call_service_json_with_args(
                    &loader,
                    "agentPresets",
                    "readDocument",
                    vec![json!("standard")],
                )
                .await
                .expect("T074 official preset registry reads standard before browser startup");
            assert_eq!(preset["agentPreset"], "standard");
            assert!(
                preset["content"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            );
        }
        managed = Some(load);
        managed_ids = Some(ids);
    } else {
        for (row, preparation) in composition.into_ordered_occurrences() {
            if row.enablement() != "enabled" {
                continue;
            }
            let prepared = preparation.unwrap_or_else(|failure| {
                panic!(
                    "package `{}` row `{}` failed at {} / {}: {}",
                    row.package(),
                    row.id(),
                    failure.phase().as_str(),
                    failure.terminal_state().as_str(),
                    failure.diagnostic(),
                )
            });
            let handle =
                cordis_core::__internal::admit_prepared_retaining_initial_failure(&root, prepared)
                    .await
                    .unwrap_or_else(|error| panic!("row `{}` admission failed: {error}", row.id()));
            admitted.push((row.id().to_owned(), handle));
        }
    }
    if !verify_managed {
        tokio::time::timeout(
            Duration::from_secs(60),
            join_all(admitted.iter().map(|(_, fiber)| fiber.ready())),
        )
        .await
        .expect("official Web graph settlement timed out");
    }

    if !verify_managed {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let settled = [
                    "web-startup",
                    "webserver",
                    "web-runtime",
                    "modules",
                    "connection",
                    "typert-loader",
                    "remote-access",
                    "typert-gateway",
                    "plugin-inventory",
                    "preset-standard",
                ]
                .into_iter()
                .all(|id| {
                    matches!(
                        admitted
                            .iter()
                            .find(|(row, _)| row == id)
                            .unwrap()
                            .1
                            .state(),
                        FiberState::Active | FiberState::Failed
                    )
                });
                if settled {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("official Web profile activation timed out");
    } else {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let settled = [
                    "web-startup",
                    "webserver",
                    "web-runtime",
                    "modules",
                    "connection",
                    "typert-loader",
                    "remote-access",
                    "typert-gateway",
                    "plugin-inventory",
                    "preset-standard",
                ]
                .into_iter()
                .all(|id| {
                    let (entry_id, _) = managed_ids.as_ref().unwrap().get(id).unwrap();
                    matches!(
                        managed
                            .as_ref()
                            .unwrap()
                            .entry(entry_id)
                            .and_then(|entry| entry.state()),
                        Some(FiberState::Active | FiberState::Failed)
                    )
                });
                if settled {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let states = managed_ids
                .as_ref()
                .unwrap()
                .iter()
                .filter_map(|(name, (id, _))| {
                    let state = managed
                        .as_ref()
                        .unwrap()
                        .entry(id)
                        .and_then(|entry| entry.state());
                    (state != Some(FiberState::Active)).then_some((name, state))
                })
                .collect::<Vec<_>>();
            panic!(
                "managed official Web profile activation timed out: {states:?}; diagnostics: {:?}",
                executor.snapshot().host_diagnostics(),
            )
        });
    }

    if verify_sessions && verify_managed {
        let preset = executor
            .call_service_json_with_args(
                &loader,
                "agentPresets",
                "readDocument",
                vec![json!("standard")],
            )
            .await
            .expect("T124 official preset registry reads standard");
        assert_eq!(preset["agentPreset"], "standard");
        assert!(
            preset["content"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
    }

    for id in [
        "web-startup",
        "webserver",
        "web-runtime",
        "modules",
        "connection",
        "typert-loader",
        "remote-access",
        "typert-gateway",
        "plugin-inventory",
    ] {
        let state = if verify_managed {
            let (entry_id, _) = managed_ids.as_ref().unwrap().get(id).unwrap();
            managed
                .as_ref()
                .unwrap()
                .entry(entry_id)
                .unwrap()
                .state()
                .unwrap()
        } else {
            admitted
                .iter()
                .find(|(row, _)| row == id)
                .unwrap()
                .1
                .state()
        };
        if state == FiberState::Failed {
            panic!("official {id} row failed");
        }
        assert_eq!(
            state,
            FiberState::Active,
            "official {id} row must activate: {:?}",
            root.runtime_snapshot()
        );
    }
    let (&listener_inode, &port) = owned_loopback_listeners()
        .iter()
        .find(|(inode, _)| !before.contains_key(inode))
        .expect("official WebServer listener");
    let missing = request(port, "GET", "missing");
    assert!(String::from_utf8_lossy(response_parts(&missing).0).starts_with("HTTP/1.1 404"));
    let upgrade = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    let wrong_host =
        request_to_authority(port, "wrong-host.invalid", "GET", "api/remote.mux", upgrade);
    assert!(
        String::from_utf8_lossy(response_parts(&wrong_host).0).starts_with("HTTP/1.1 403"),
        "T068 stage host-refusal: original Host fence must reject an untrusted authority"
    );
    let wrong_origin = request_with_headers(
        port,
        "GET",
        "api/remote.mux",
        &format!("Origin: https://wrong-origin.invalid\r\n{upgrade}"),
    );
    assert!(
        String::from_utf8_lossy(response_parts(&wrong_origin).0).starts_with("HTTP/1.1 403"),
        "T068 stage origin-refusal: matching-site request with a foreign Origin must be rejected"
    );
    let cross_site = request_with_headers(
        port,
        "GET",
        "api/remote.mux",
        &format!("Origin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\n{upgrade}"),
    );
    assert!(
        String::from_utf8_lossy(response_parts(&cross_site).0).starts_with("HTTP/1.1 403"),
        "T068 stage trust-refusal: original Host/Origin fence must reject cross-site WebSocket"
    );
    let graph = executor
        .call_service_json(&cmdline, "clientModules", "graph")
        .await
        .unwrap();
    if !verify_profile {
        // Historical evidence captured ec6c0bbce2f8. Compare this run
        // with Node on the same files because DSH hashes their timestamps.
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let node = std::env::var_os("CORDIS_T067_NODE").unwrap_or_else(|| "node".into());
        let reference = Command::new(node)
            .arg(manifest.join("scripts/t066-node-catalog.mjs"))
            .arg(&upstream)
            .arg(manifest.join("../../docs/research/cordis-rs/dsh-web-inventory.json"))
            .output()
            .expect("run the Node catalog oracle");
        assert!(
            reference.status.success(),
            "Node catalog oracle failed: {}",
            String::from_utf8_lossy(&reference.stderr)
        );
        let expected: serde_json::Value =
            serde_json::from_slice(&reference.stdout).expect("Node catalog graph");
        assert_eq!(graph, expected, "same-input Node boot graph");
        assert_eq!(graph["entries"].as_array().unwrap().len(), 73);
        assert_eq!(graph["batches"].as_array().unwrap().len(), 3);
    }
    let batch = graph["batches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|batch| batch["phase"] == "application")
        .expect("application batch");
    let batch_path = batch["url"]
        .as_str()
        .expect("application batch URL")
        .trim_start_matches('/');

    let first = request(port, "GET", batch_path);
    let (headers, body) = response_parts(&first);
    let headers = String::from_utf8_lossy(headers);
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-type: text/javascript")
    );
    let body = decode_chunked(body);
    assert!(!body.is_empty());
    assert!(
        body.windows(b"sourceMappingURL".len())
            .any(|part| part == b"sourceMappingURL")
    );
    let second = request(port, "GET", batch_path);
    assert_eq!(
        decode_chunked(response_parts(&second).1),
        body,
        "immutable bundle bytes"
    );
    let head = request(port, "HEAD", batch_path);
    let (head_headers, head_body) = response_parts(&head);
    assert!(String::from_utf8_lossy(head_headers).starts_with("HTTP/1.1 200"));
    assert!(head_body.is_empty());

    for batch in graph["batches"].as_array().unwrap() {
        let path = batch["url"].as_str().unwrap().trim_start_matches('/');
        let response = request(port, "GET", path);
        let (headers, encoded) = response_parts(&response);
        let headers = String::from_utf8_lossy(headers).to_ascii_lowercase();
        assert!(headers.starts_with("http/1.1 200"));
        assert!(headers.contains("content-type: text/javascript"));
        let source = decode_chunked(encoded);
        let trailer = source
            .windows(b"//# sourceMappingURL=".len())
            .rposition(|window| window == b"//# sourceMappingURL=")
            .expect("official batch source-map trailer");
        let map = std::str::from_utf8(&source[trailer + b"//# sourceMappingURL=".len()..])
            .unwrap()
            .trim();
        let map_path = if map.starts_with("??") {
            format!("plugins/{map}")
        } else {
            format!(
                "{}/{}",
                path.rsplit_once('/').map_or("", |(base, _)| base),
                map
            )
        };
        let map_response = request(port, "GET", map_path.trim_start_matches('/'));
        let (map_headers, map_body) = response_parts(&map_response);
        let map_headers = String::from_utf8_lossy(map_headers).to_ascii_lowercase();
        assert!(
            map_headers.starts_with("http/1.1 200"),
            "batch {path} trailer {map:?} resolved {map_path:?}: {map_headers}"
        );
        assert!(map_headers.contains("content-type: application/json"));
        let map_body = decode_chunked(map_body);
        let parsed: serde_json::Value = serde_json::from_slice(&map_body).unwrap();
        assert_eq!(parsed["version"], 3);
    }

    let auth_url = runtime.path().join("authenticated-url");
    let observer = spawn_package(
        &root,
        &executor,
        &domain,
        "t067/connection-observer",
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios/t067-browser-url"),
        json!({"outputPath": auth_url.to_string_lossy()}),
    )
    .await;
    assert_eq!(observer.state(), FiberState::Active);
    if verify_event_reconnect {
        let trigger = spawn_package(
            &root,
            &executor,
            &domain,
            "t070/event-trigger",
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios/t070-event-trigger"),
            json!({}),
        )
        .await;
        assert_eq!(trigger.state(), FiberState::Active);
    }
    let authenticated_url = fs::read_to_string(&auth_url).expect("official authenticated URL");
    assert!(authenticated_url.starts_with(&format!("http://127.0.0.1:{port}/?token=")));
    if let Some(previous) = &previous_restart {
        assert_ne!(
            (
                previous["processId"].as_u64(),
                previous["processStartTicks"].as_u64(),
            ),
            (
                Some(u64::from(std::process::id())),
                Some(process_start_ticks()),
            ),
            "T073 fresh Host must be a distinct OS process generation"
        );
        assert_ne!(
            previous["launchCredentialDigest"],
            json!(launch_token_digest(&authenticated_url)),
            "T073 fresh Host process must not reuse the old private launch credential"
        );
    }
    let chromium = std::env::var_os("CORDIS_T067_CHROMIUM")
        .expect("CORDIS_T067_CHROMIUM points to a Chromium executable");
    let node = std::env::var_os("CORDIS_T067_NODE").unwrap_or_else(|| "node".into());
    let timeout_probe_pid = runtime.path().join("timeout-probe-child-pid");
    let mut timeout_probe = Command::new(&node);
    timeout_probe
        .arg("-e")
        .arg(r#"const {fork} = require('node:child_process');
const {renameSync, writeFileSync} = require('node:fs');
const child = fork(process.execPath, [], {
  execArgv: ['-e', "process.on('SIGTERM', () => {}); setInterval(() => {}, 1000); process.send('ready')"],
  stdio: ['ignore', 'ignore', 'ignore', 'ipc'],
});
child.once('message', () => {
  const path = process.argv[1];
  writeFileSync(path + '.pending', String(child.pid));
  renameSync(path + '.pending', path);
});
setInterval(() => {}, 1000);"#)
        .arg(&timeout_probe_pid);
    assert!(
        run_owned_process(
            timeout_probe,
            Duration::from_millis(500),
            true,
            Some(&timeout_probe_pid)
        )
        .expect_err("T068 timeout probe must enter owned process cleanup")
        .contains("timed out and was reaped"),
        "T068 stage process-timeout: owned process group must reach a joined terminal state"
    );
    let timeout_probe_child = fs::read_to_string(&timeout_probe_pid)
        .expect("T068 timeout probe must publish its owned descendant")
        .parse::<u32>()
        .expect("T068 timeout probe descendant PID");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while process_is_live(timeout_probe_child) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !process_is_live(timeout_probe_child),
        "T068 stage process-timeout: descendant survived owned process-group cleanup"
    );
    fs::remove_file(timeout_probe_pid).expect("remove T068 timeout probe receipt");
    let stop_load = Arc::new(AtomicBool::new(false));
    let completed_commands = Arc::new(AtomicUsize::new(0));
    let load_executor = executor.clone();
    let load_caller = cmdline.clone();
    let load_stop = stop_load.clone();
    let load_completed = completed_commands.clone();
    let command_load = (!verify_managed).then(|| {
        tokio::spawn(async move {
            while !load_stop.load(Ordering::Acquire) {
                let graph = load_executor
                    .call_service_json(&load_caller, "clientModules", "graph")
                    .await
                    .expect("sustained actor command must complete");
                assert!(graph["rev"].is_string());
                load_completed.fetch_add(1, Ordering::Release);
            }
        })
    });
    if command_load.is_some() {
        tokio::time::timeout(Duration::from_secs(10), async {
            while completed_commands.load(Ordering::Acquire) < 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("sustained command load must begin before delayed browser request");
    }

    let netlog = runtime.path().join("chromium-netlog.json");
    let profile = runtime.path().join("chromium-profile");
    let mut browser = Command::new(&node);
    browser
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/t068-browser.mjs"))
        .arg(chromium)
        .arg(&auth_url)
        .arg(&profile)
        .arg(&netlog)
        .env(
            "CORDIS_T068_MANAGED",
            if verify_managed { "1" } else { "0" },
        );
    if verify_event_reconnect {
        browser.arg("--event-reconnect");
    } else if settings_mutation_expected {
        browser.arg("--settings-mutate");
    } else if verify_settings {
        browser.arg("--settings-read");
    } else if verify_workspace_files {
        browser.arg(if verify_file_transfer {
            "--file-transfer"
        } else {
            "--workspace-files"
        });
        browser.env(
            "CORDIS_T077_WORKSPACE_ROOT",
            runtime.path().join("deepseek-harness/default-workspace"),
        );
        if verify_file_transfer {
            browser.env(
                "CORDIS_T078_UPLOAD_SOURCE",
                runtime.path().join("t078-upload.bin"),
            );
            browser.env(
                "CORDIS_T078_DOWNLOAD_DIR",
                runtime.path().join("t078-downloads"),
            );
            browser.env("CORDIS_T078_DSH_HOME", runtime.path());
            browser.env("CORDIS_T078_HOST_PID", std::process::id().to_string());
        }
    } else if verify_terminal_shell {
        browser.arg(if verify_plugin_lazy {
            "--plugin-lazy"
        } else {
            "--terminal-shell"
        });
        browser.env(
            "CORDIS_T077_WORKSPACE_ROOT",
            runtime.path().join("deepseek-harness/default-workspace"),
        );
    } else if verify_interaction {
        browser.arg("--interaction");
    } else if verify_prompt_receipt {
        browser.arg("--prompt-receipt");
    } else if verify_sessions {
        browser.arg("--sessions");
    }
    let result_file = runtime.path().join("t071-browser-result.json");
    if verify_settings {
        browser.env("CORDIS_T071_RESULT_FILE", &result_file);
    }
    let browser_result_path = result_file.clone();
    let browser = tokio::task::spawn_blocking(move || {
        if verify_settings {
            run_settings_browser(browser, &browser_result_path, Duration::from_secs(45))
        } else {
            run_owned_process(
                browser,
                Duration::from_secs(if verify_interaction { 75 } else { 45 }),
                true,
                None,
            )
        }
    });
    let browser = browser.await.expect("join owned browser task");
    stop_load.store(true, Ordering::Release);
    if let Some(command_load) = command_load {
        command_load.await.expect("sustained command task joins");
    } else {
        let post_mutation_graph = tokio::time::timeout(
            Duration::from_secs(10),
            executor.call_service_json(&cmdline, "clientModules", "graph"),
        )
        .await
        .expect("managed mutation must leave the actor command stream responsive")
        .expect("post-mutation actor command succeeds");
        assert_eq!(post_mutation_graph["rev"], graph["rev"]);
        completed_commands.store(32, Ordering::Release);
    }
    let browser = browser.expect("T068 stage browser-session: bounded owned process completion");
    assert!(
        completed_commands.load(Ordering::Acquire) >= 32,
        "actor command stream must keep progressing while Chromium waits on Node readiness"
    );
    if !verify_settings
        && !browser.status.success()
        && let Some((load, catalog, restart_id, ids, packages)) = stage_restart.as_ref()
    {
        let mut stage = restart_stage_composition(
            &executor,
            load,
            catalog,
            restart_id,
            ids,
            packages,
            source_inventory,
        )
        .await;
        stage.as_object_mut().unwrap().extend(
            stage_authority
                .as_ref()
                .unwrap()
                .as_object()
                .unwrap()
                .clone(),
        );
        stage["browser"] = json!({ "passed": false, "exitCode": browser.status.code() });
        finish_graph(
            &root,
            &executor,
            managed.take(),
            listener_inode,
            port,
            Some(stage),
        )
        .await;
    }
    assert!(
        verify_settings || browser.status.success(),
        "Chromium failed: {}",
        String::from_utf8_lossy(&browser.stderr)
    );
    let browser_status = browser.status;
    let browser_result = if verify_settings {
        fs::read(&result_file).expect("T071 browser result file")
    } else {
        browser.stdout
    };
    let browser: serde_json::Value =
        serde_json::from_slice(&browser_result).expect("Chromium result JSON");
    assert_eq!(browser["bootRev"], graph["rev"]);
    assert_eq!(
        browser["entryCount"],
        graph["entries"].as_array().unwrap().len()
    );
    assert_eq!(
        browser["batchCount"],
        graph["batches"].as_array().unwrap().len()
    );
    assert_eq!(browser["loaderMode"], "live");
    if verify_managed {
        assert_eq!(browser["bootSurface"], false);
        assert!(!browser["rootText"].as_str().unwrap().is_empty());
    } else {
        assert_eq!(browser["bootSurface"], true);
        assert!(browser["rootText"].as_str().unwrap().contains("HARNESS"));
    }
    assert_eq!(browser["anonymousStatus"], 401);
    assert_eq!(browser["anonymousRpc"]["status"], 401);
    assert_eq!(browser["anonymousRpc"]["body"], "unauthorized");
    assert_eq!(browser["loginRedirectObserved"], true);
    assert_eq!(browser["cleanLocation"], true);
    assert_eq!(browser["authCookie"]["httpOnly"], true);
    assert_eq!(browser["authCookie"]["sameSite"], "Strict");
    assert_eq!(browser["authCookie"]["path"], "/");
    assert_eq!(browser["authCookie"]["domain"], "127.0.0.1");
    assert_eq!(browser["authCookie"]["secure"], false);
    assert_eq!(browser["muxHandshakeStatus"], 101);
    if !verify_settings {
        assert_eq!(browser["remote"]["inventory"]["status"], 200);
        assert_eq!(browser["remote"]["inventory"]["body"]["result"]["ok"], true);
        let inventory_entries =
            browser["remote"]["inventory"]["body"]["result"]["value"]["entries"]
                .as_array()
                .expect("pluginInventory/list returns its original entries array");
        assert!(inventory_entries.len() >= 150);
        assert!(
            inventory_entries
                .iter()
                .any(|entry| { entry["moduleName"] == "@deepseek-ai/dsh-host-plugin-inventory" })
        );
        assert_eq!(browser["remote"]["invalidArguments"]["status"], 200);
        assert_eq!(
            browser["remote"]["invalidArguments"]["body"]["result"]["error"]["code"],
            "gateway/arguments-invalid"
        );
        assert_eq!(browser["remote"]["missingMethod"]["status"], 404);
        assert_eq!(browser["remote"]["missingMethod"]["body"], "not found");
    }
    if verify_workspace_files {
        assert_eq!(browser["workspaceUi"]["create"]["status"], 200);
        assert_eq!(
            browser["workspaceUi"]["create"]["body"]["result"]["ok"],
            true
        );
        assert_eq!(browser["workspaceUi"]["filesPage"]["page"], true);
        assert_eq!(browser["workspaceUi"]["directory"]["found"], true);
        assert_eq!(browser["workspaceUi"]["entries"]["text"], "hello.txt");
        assert_eq!(browser["workspaceUi"]["entries"]["binary"], "binary.bin");
        assert!(
            browser["workspaceUi"]["preview"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("T077 workspace text"))
        );
        assert_eq!(browser["workspaceUi"]["rpc"]["textBytes"]["status"], 200);
        assert_eq!(
            browser["workspaceUi"]["rpc"]["textBytes"]["data"],
            json!([
                84, 48, 55, 55, 32, 119, 111, 114, 107, 115, 112, 97, 99, 101, 32, 116, 101, 120,
                116, 10, 115, 101, 99, 111, 110, 100, 32, 108, 105, 110, 101, 10
            ])
        );
        assert_eq!(browser["workspaceUi"]["rpc"]["binaryBytes"]["status"], 200);
        assert_eq!(
            browser["workspaceUi"]["rpc"]["binaryBytes"]["data"],
            json!([84, 48, 55, 55, 0, 98, 105, 110, 97, 114, 121, 255])
        );
        assert_eq!(
            browser["workspaceUi"]["rpc"]["missing"]["body"]["result"]["error"]["code"],
            "workspace-file/not-found"
        );
        assert_eq!(
            browser["workspaceUi"]["rpc"]["unreadable"]["body"]["result"]["error"]["code"],
            "workspace-file/not-text"
        );
        if verify_file_transfer {
            assert_eq!(
                browser["workspaceUi"]["transfer"]["upload"]["rendered"],
                true
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["upload"]["response"]["ok"],
                true
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["upload"]["storedBytes"],
                json!([84, 48, 55, 56, 0, 117, 112, 108, 111, 97, 100, 255, 128])
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["download"]["name"],
                "binary.bin"
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["download"]["bytes"],
                json!([84, 48, 55, 55, 0, 98, 105, 110, 97, 114, 121, 255])
            );
            assert_eq!(
                browser["workspaceUi"]["transfer"]["failure"]["filesAfterDownload"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        } else {
            assert_eq!(browser["workspaceUi"]["reloaded"]["control"], true);
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["request"]["method"],
                "workspaceFiles/read"
            );
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["request"]["payload"]["args"]["workspaceFileScopeId"],
                browser["workspaceUi"]["sessionId"]
            );
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["request"]["payload"]["args"]["path"],
                "t077-workspace/hello.txt"
            );
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["response"]["rpcId"],
                browser["workspaceUi"]["reloaded"]["request"]["rpcId"]
            );
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["beforeDigest"],
                "28753b7d2c4445f653d8799b5985bd6c9c38dea565827e4b58feb01e7d76d7a7"
            );
            assert_eq!(
                browser["workspaceUi"]["reloaded"]["afterDigest"],
                "b2bf1e66c43a39d4022957069fe0596fbc9ca9508838ca1951cddf4f9bdc8578"
            );
        }
    } else if verify_sessions && !verify_plugin_lazy && !verify_interaction {
        assert_eq!(browser["sessionUi"]["create"]["status"], 200);
        assert_eq!(browser["sessionUi"]["create"]["body"]["result"]["ok"], true);
        assert_eq!(browser["sessionUi"]["prompt"]["status"], 200);
        assert_eq!(browser["sessionUi"]["prompt"]["body"]["result"]["ok"], true);
        assert_eq!(
            browser["sessionUi"]["prompt"]["body"]["result"]["value"]["accepted"],
            true
        );
        assert_eq!(browser["sessionUi"]["rendered"]["prompt"], true);
        assert_eq!(browser["sessionUi"]["list"]["exists"], true);
        assert!(browser["sessionUi"]["sessionId"].as_str().is_some());
        assert_eq!(
            browser["sessionUi"]["list"]["sessionId"],
            browser["sessionUi"]["sessionId"]
        );
        assert_eq!(browser["sessionUi"]["stream"]["promptObserved"], true);
        assert!(
            browser["sessionUi"]["stream"]["promptRpcId"]
                .as_str()
                .is_some()
        );
        assert_eq!(
            browser["sessionUi"]["stream"]["durablePromptRpcId"],
            browser["sessionUi"]["stream"]["promptRpcId"]
        );
        assert!(
            browser["sessionUi"]["stream"]["streamId"]
                .as_str()
                .is_some()
        );
        assert_eq!(browser["sessionUi"]["stream"]["decoyRejected"], true);
        assert_eq!(
            browser["sessionUi"]["stream"]["selectorIdentity"],
            "received/same-socket/exact-session-stream/v1"
        );
        assert_eq!(browser["sessionUi"]["stream"]["candidateDecoyCount"], 1);
        assert_eq!(browser["sessionUi"]["stream"]["selectedDecoyCount"], 0);
        assert_eq!(browser["sessionUi"]["history"]["prompt"], true);
        assert!(
            browser["sessionUi"]["list"]["text"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
        if verify_session_reply {
            assert_eq!(browser["sessionUi"]["rendered"]["reply"], true);
            assert_eq!(browser["sessionUi"]["rendered"]["replyCount"], 1);
            assert_eq!(
                browser["sessionUi"]["stream"]["deltas"],
                json!(["T074 ", "model reply"])
            );
            assert_eq!(
                browser["sessionUi"]["stream"]["usage"],
                json!({
                    "inputTokens": 7, "outputTokens": 4, "totalTokens": 11
                })
            );
            assert_eq!(
                browser["sessionUi"]["stream"]["finish"],
                json!({ "kind": "stop" })
            );
            assert_eq!(browser["sessionUi"]["history"]["reply"], true);
            assert_eq!(browser["sessionUi"]["history"]["replyCount"], 1);
            assert_eq!(browser["sessionUi"]["stream"]["assistantMessageCount"], 1);
        }
        if verify_prompt_receipt {
            assert_eq!(browser["sessionUi"]["rendered"]["reply"], false);
            assert_eq!(browser["sessionUi"]["history"]["reply"], false);
        }
    }
    assert_eq!(browser["muxClosed"], true);
    assert_eq!(browser["pageClosed"], true);
    let selected_preference = verify_settings.then(|| {
        if settings_mutation_expected {
            browser["settingsUi"]["mutation"]["current"]["value"]["preference"]
                .as_str()
                .expect("T072 selected preference")
                .to_owned()
        } else {
            browser["settingsUi"]["evidence"]["namespace"]["value"]["preference"]
                .as_str()
                .expect("T071 rendered preference")
                .to_owned()
        }
    });
    if verify_event_reconnect {
        assert_eq!(
            browser["eventReconnect"]["before"]["event"],
            "commands/change"
        );
        assert_eq!(browser["eventReconnect"]["before"]["args"], json!([]));
        assert_eq!(browser["eventReconnect"]["interrupted"], true);
        assert_eq!(browser["eventReconnect"]["generationCount"], 2);
        assert_ne!(
            browser["eventReconnect"]["initialRequestId"],
            browser["eventReconnect"]["replacementRequestId"],
            "T070 reconnect must use a new physical WebSocket generation"
        );
        assert_eq!(
            browser["eventReconnect"]["after"]["event"],
            "commands/change"
        );
        assert_eq!(browser["eventReconnect"]["after"]["args"], json!([]));
    }
    if verify_settings {
        assert_eq!(browser["settingsRead"]["status"], 200);
        assert_eq!(browser["settingsRead"]["body"]["result"]["ok"], true);
        let namespaces = browser["settingsRead"]["body"]["result"]["value"]["namespaces"]
            .as_array()
            .expect("T071 Settings describe returns namespaces");
        assert!(
            !namespaces.is_empty(),
            "T071 Settings model must not be empty"
        );
        assert!(namespaces.iter().any(|namespace| {
            namespace["schema"].is_object()
                && namespace.get("value").is_some()
                && namespace["revision"].is_number()
        }));
        assert_eq!(
            browser["settingsUi"]["opened"], true,
            "T071 Settings UI evidence: {}",
            browser["settingsUi"]
        );
        assert_eq!(browser["settingsUi"]["via"], "account-menu");
        assert_eq!(
            browser["settingsUi"]["evidence"]["namespace"]["ns"],
            "ui-theme"
        );
        assert_eq!(
            browser["settingsUi"]["evidence"]["control"]["pressed"],
            "true"
        );
        assert!(
            browser["settingsUi"]["evidence"]["control"]["choices"]
                .as_array()
                .is_some_and(|choices| choices.len() >= 3)
        );
        assert!(
            browser["settingsUi"]["text"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
        if !settings_mutation_expected {
            assert!(
                browser["rpc"]
                    .as_array()
                    .is_some_and(|requests| requests.iter().all(|request| request["postData"]
                        .as_str()
                        .is_none_or(|body| !body.contains("settings/mutate")
                            && !body.contains("settings/update")
                            && !body.contains("settings/replace"))))
            );
        }
        let requests = browser["requests"]
            .as_array()
            .expect("T071 records every browser request pathname");
        assert!(
            requests
                .iter()
                .any(|request| request["pathname"] == "/api/settings/describe")
        );
        if !settings_mutation_expected {
            assert!(requests.iter().all(|request| !matches!(
                request["pathname"].as_str(),
                Some("/api/settings/mutate" | "/api/settings/update" | "/api/settings/replace")
            )));
        } else {
            let mutation = &browser["settingsUi"]["mutation"];
            assert!(
                mutation["current"]["revision"].as_u64().unwrap()
                    > mutation["before"]["revision"].as_u64().unwrap(),
                "T072 mutation: {mutation}; rpc: {}",
                browser["rpc"]
            );
            assert_ne!(
                mutation["current"]["value"]["preference"],
                mutation["before"]["value"]["preference"]
            );
            assert_eq!(
                mutation["conflict"]["body"]["result"]["error"]["code"],
                "settings/conflict"
            );
            assert_eq!(
                mutation["invalid"]["body"]["result"]["error"]["code"],
                "settings/rejected"
            );
            assert_eq!(
                mutation["invalid"]["body"]["result"]["error"]["message"],
                "invalid config:\n  - $.preference expected \"light\" | \"dark\" | \"system\" but got \"t072-invalid-theme\" (at preference)"
            );
            assert_eq!(
                mutation["invalid"]["body"]["result"]["error"]["details"],
                json!({ "ns": "ui-theme" })
            );
            assert_eq!(mutation["statePreservedAfterConflict"], true);
            assert_eq!(mutation["statePreservedAfterInvalid"], true);
            assert_eq!(mutation["renderedSelection"], "true");
            assert_eq!(mutation["volatile"]["result"]["body"]["result"]["ok"], true);
            assert!(
                mutation["volatile"]["current"]["revision"].as_u64()
                    > mutation["volatile"]["before"]["revision"].as_u64()
            );
            assert_eq!(
                mutation["volatile"]["current"]["value"]["welcomeNoticeVersion"],
                mutation["volatile"]["value"]
            );
            let (theme_id, _) = managed_ids
                .as_ref()
                .unwrap()
                .get("ui-theme")
                .expect("T072 managed ui-theme identity after mutation");
            let current_theme = managed
                .as_ref()
                .unwrap()
                .entry(theme_id)
                .expect("T072 managed ui-theme occurrence after mutation");
            assert_eq!(
                current_theme.fiber_id(),
                managed_theme_fiber_id,
                "official live update preserves the Core Fiber identity"
            );
            assert_eq!(
                current_theme.configuration().unwrap()["preference"],
                mutation["current"]["value"]["preference"],
                "managed declaration follows the official Entry update"
            );
            let update_probe = executor
                .call_service_json(&loader, "t072UpdateProbe", "snapshot")
                .await
                .expect("T072 plugin-owned update probe");
            assert_eq!(update_probe["id"], "ui-theme");
            assert_eq!(update_probe["sameUid"], true);
            assert_eq!(
                update_probe["rawPreference"], mutation["current"]["value"]["preference"],
                "plugin raw configuration follows the official Entry update"
            );
            assert_eq!(
                update_probe["internalUpdateCount"].as_u64(),
                Some(0),
                "volatile-only official Entry update does not enter the ordinary update waterfall"
            );
            assert!(
                update_probe["volatileUpdates"]
                    .as_array()
                    .is_some_and(|updates| !updates.is_empty()),
                "plugin-owned loader/volatile-update observes the accepted volatile update: {update_probe}"
            );
            assert_eq!(
                update_probe["commitPreferences"].as_array().map(Vec::len),
                Some(0),
                "official Entry update suppresses the internal persistence notification"
            );
            let patch = fs::read_to_string(
                settings_profile_dir
                    .as_ref()
                    .unwrap()
                    .join("cordis.patch.yml"),
            )
            .expect("T072 persisted patch");
            assert!(patch.contains("ui-theme") && patch.contains("preference"));
            let app_boot = deno_core::ModuleSpecifier::from_file_path(
                upstream.join("packages/boot/app-boot/lib/index.js"),
            )
            .expect("T072 app-boot entry URL");
            let compose = Command::new(&node)
                .arg("--input-type=module")
                .arg("-e")
                .arg(format!(
                    "import {{composeEntries,loadProfileDirectory}} from {}; const loaded=loadProfileDirectory('dsh',process.argv[1],process.argv[2]); const flatten=rows=>rows.flatMap(row=>[row,...row.group&&Array.isArray(row.config)?flatten(row.config):[]]); const row=flatten(composeEntries([...loaded.layers.map(layer=>layer.patches),loaded.patches])).find(row=>row.id==='ui-theme'); process.stdout.write(JSON.stringify(row?.config??null));",
                    serde_json::to_string(app_boot.as_str()).unwrap(),
                ))
                .arg(settings_profile_dir.as_ref().unwrap())
                .arg(upstream.join("package.json"))
                .output()
                .expect("T072 fresh profile composition process");
            assert!(
                compose.status.success(),
                "fresh profile composition failed: {}",
                String::from_utf8_lossy(&compose.stderr)
            );
            let rehydrated: serde_json::Value =
                serde_json::from_slice(&compose.stdout).expect("T072 composed profile config");
            assert_eq!(
                rehydrated["preference"], mutation["current"]["value"]["preference"],
                "fresh profile process rehydrates the exact selected preference"
            );
        }
        let mux_frames = browser["muxFrames"]
            .as_array()
            .expect("T071 decodes original mux WebSocket frames");
        assert!(
            !mux_frames.is_empty(),
            "T071 must observe original mux traffic"
        );
        assert!(mux_frames.iter().all(|frame| {
            frame["direction"].is_string()
                && frame.get("value").is_some()
                && (settings_mutation_expected
                    || serde_json::to_string(&frame["value"]).is_ok_and(|value| {
                        !value.contains("settings/mutate")
                            && !value.contains("settings/update")
                            && !value.contains("settings/replace")
                    }))
        }));
        assert_eq!(loader.state(), FiberState::Active);
        if let Some(previous) = &previous_restart {
            let expected = previous["selectedPreference"]
                .as_str()
                .expect("T073 persisted selected preference");
            assert_eq!(selected_preference.as_deref(), Some(expected));
            let (theme_id, _) = managed_ids
                .as_ref()
                .unwrap()
                .get("ui-theme")
                .expect("T073 managed ui-theme identity");
            assert_eq!(
                managed
                    .as_ref()
                    .unwrap()
                    .entry(theme_id)
                    .expect("T073 managed ui-theme occurrence")
                    .configuration()
                    .expect("T073 effective ui-theme configuration")["preference"],
                expected,
                "fresh managed declaration must restore the persisted official Settings value"
            );
        }
    }
    if verify_plugin_lazy {
        assert_eq!(browser["pluginUi"]["panelClicked"], true);
        assert_eq!(browser["pluginUi"]["initialPage"]["present"], true);
        assert_eq!(browser["pluginUi"]["initialPage"]["busy"], "false");
        assert_eq!(browser["pluginUi"]["page"]["present"], true);
        assert_eq!(browser["pluginUi"]["page"]["busy"], "false");
        let packages = browser["pluginUi"]["page"]["packages"].as_array().unwrap();
        let items = browser["pluginUi"]["page"]["items"].as_array().unwrap();
        assert!(!packages.is_empty() || !items.is_empty());
        assert_eq!(
            browser["pluginUi"]["detail"]["id"],
            browser["pluginUi"]["subject"]["id"]
        );
        assert_eq!(browser["pluginUi"]["listRpc"]["status"], 200);
        assert_eq!(browser["pluginUi"]["lazyBefore"], 0);
        assert_eq!(browser["pluginUi"]["lazyChunk"]["status"], 200);
        assert_eq!(browser["pluginUi"]["lazyChunk"]["terminalMounted"], true);
    }
    if verify_interaction {
        assert_eq!(browser["interactionUi"]["prompt"]["status"], 200);
        assert_eq!(
            browser["interactionUi"]["prompt"]["body"]["result"]["ok"],
            true
        );
        assert_eq!(browser["interactionUi"]["pending"]["option"], true);
        assert_eq!(browser["interactionUi"]["answered"]["optionClicked"], true);
        assert_eq!(browser["interactionUi"]["answered"]["submitClicked"], true);
        assert_eq!(browser["interactionUi"]["settled"]["pending"], false);
        assert_eq!(
            browser["interactionUi"]["call"]["name"],
            "ask_user_question"
        );
        assert_eq!(
            browser["interactionUi"]["result"]["callId"],
            browser["interactionUi"]["call"]["callId"]
        );
        assert_eq!(browser["interactionUi"]["result"]["isError"], false);
    }
    let resources = browser["resources"].as_array().unwrap();
    for batch in graph["batches"].as_array().unwrap() {
        assert!(
            resources.iter().any(|resource| resource
                .as_str()
                .is_some_and(|url| url.contains(batch["url"].as_str().unwrap()))),
            "Chromium did not load official batch {}",
            batch["url"]
        );
    }

    let stage_composition = if let Some((load, catalog, restart_id, ids, packages)) = stage_restart
    {
        let mut stage = restart_stage_composition(
            &executor,
            &load,
            &catalog,
            &restart_id,
            &ids,
            &packages,
            source_inventory,
        )
        .await;
        stage.as_object_mut().unwrap().extend(
            stage_authority
                .as_ref()
                .unwrap()
                .as_object()
                .unwrap()
                .clone(),
        );
        stage["browser"] = json!({
            "passed": browser_status.success(),
            "exitCode": browser_status.code(),
        });
        Some(stage)
    } else {
        None
    };
    let terminal = finish_graph(
        &root,
        &executor,
        managed,
        listener_inode,
        port,
        stage_composition,
    )
    .await;
    if verify_workspace_files {
        if let Some(receipt) = std::env::var_os("CORDIS_T077_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "workspace-files",
                    "sessionId": browser["workspaceUi"]["sessionId"],
                    "officialUi": {
                        "filesPage": browser["workspaceUi"]["filesPage"]["page"],
                        "directory": browser["workspaceUi"]["directory"]["found"],
                        "textEntry": browser["workspaceUi"]["entries"]["text"],
                        "binaryEntry": browser["workspaceUi"]["entries"]["binary"],
                        "previewText": browser["workspaceUi"]["preview"]["text"],
                        "persistedAfterReload": browser["workspaceUi"]["reloaded"]["text"]
                            .as_str()
                            .is_some_and(|text| text.contains("T077 workspace text after reload")
                                && !text.contains("T077 workspace text\nsecond line")),
                        "reload": {
                            "request": browser["workspaceUi"]["reloaded"]["request"],
                            "response": browser["workspaceUi"]["reloaded"]["response"],
                            "beforeDigest": browser["workspaceUi"]["reloaded"]["beforeDigest"],
                            "afterDigest": browser["workspaceUi"]["reloaded"]["afterDigest"],
                        },
                    },
                    "rpc": browser["workspaceUi"]["rpc"],
                    "terminal": {
                        "muxClosed": browser["muxClosed"],
                        "pageClosed": browser["pageClosed"],
                        "instances": terminal.live_instances(),
                        "contextHandles": terminal.live_context_handles(),
                        "generationHandles": terminal.live_generation_handles(),
                        "isolateHandles": terminal.live_isolate_handles(),
                        "unjoinedThreads": terminal.unjoined_actor_threads(),
                    },
                }))
                .expect("T077 receipt JSON"),
            )
            .expect("write T077 acceptance receipt");
        }
    }
    if verify_file_transfer {
        if let Some(receipt) = std::env::var_os("CORDIS_T078_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "file-transfer",
                    "sessionId": browser["workspaceUi"]["sessionId"],
                    "transfer": browser["workspaceUi"]["transfer"],
                    "rpcFailures": {
                        "missing": browser["workspaceUi"]["rpc"]["missing"],
                        "unreadable": browser["workspaceUi"]["rpc"]["unreadable"],
                    },
                    "terminal": {
                        "muxClosed": browser["muxClosed"],
                        "pageClosed": browser["pageClosed"],
                        "instances": terminal.live_instances(),
                        "contextHandles": terminal.live_context_handles(),
                        "generationHandles": terminal.live_generation_handles(),
                        "isolateHandles": terminal.live_isolate_handles(),
                        "unjoinedThreads": terminal.unjoined_actor_threads(),
                    },
                }))
                .expect("T078 receipt JSON"),
            )
            .expect("write T078 acceptance receipt");
        }
    }
    if verify_terminal_shell {
        if let Some(receipt) = std::env::var_os("CORDIS_T079_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "terminal-shell",
                    "nodeVersion": browser["nodeVersion"],
                    "sessionId": browser["terminalUi"]["sessionId"],
                    "terminalUi": browser["terminalUi"],
                    "terminal": {
                        "muxClosed": browser["muxClosed"],
                        "pageClosed": browser["pageClosed"],
                        "domainLedger": terminal.terminal_domain_ledger(),
                        "cleanupError": terminal.terminal_cleanup_error(),
                        "instances": terminal.live_instances(),
                        "contextHandles": terminal.live_context_handles(),
                        "generationHandles": terminal.live_generation_handles(),
                        "isolateHandles": terminal.live_isolate_handles(),
                        "unjoinedThreads": terminal.unjoined_actor_threads(),
                    },
                }))
                .expect("T079 receipt JSON"),
            )
            .expect("write T079 acceptance receipt");
        }
    }
    if verify_plugin_lazy {
        if let Some(receipt) = std::env::var_os("CORDIS_T080_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "plugin-lazy",
                    "sessionId": browser["terminalUi"]["sessionId"],
                    "pluginUi": browser["pluginUi"],
                    "terminalUi": {
                        "output": browser["terminalUi"]["output"],
                        "ended": browser["terminalUi"]["ended"],
                        "streamClosed": browser["terminalUi"]["streamClosed"],
                    },
                    "terminal": {
                        "muxClosed": browser["muxClosed"],
                        "pageClosed": browser["pageClosed"],
                        "domainLedger": terminal.terminal_domain_ledger(),
                        "cleanupError": terminal.terminal_cleanup_error(),
                        "instances": terminal.live_instances(),
                        "contextHandles": terminal.live_context_handles(),
                        "generationHandles": terminal.live_generation_handles(),
                        "isolateHandles": terminal.live_isolate_handles(),
                        "unjoinedThreads": terminal.unjoined_actor_threads(),
                    },
                }))
                .expect("T080 receipt JSON"),
            )
            .expect("write T080 acceptance receipt");
        }
    }
    if verify_interaction {
        if let Some(receipt) = std::env::var_os("CORDIS_T081_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "interaction",
                    "interactionUi": browser["interactionUi"],
                    "terminal": {
                        "muxClosed": browser["muxClosed"],
                        "pageClosed": browser["pageClosed"],
                        "domainLedger": terminal.terminal_domain_ledger(),
                        "cleanupError": terminal.terminal_cleanup_error(),
                        "instances": terminal.live_instances(),
                        "contextHandles": terminal.live_context_handles(),
                        "generationHandles": terminal.live_generation_handles(),
                        "isolateHandles": terminal.live_isolate_handles(),
                        "unjoinedThreads": terminal.unjoined_actor_threads(),
                    },
                }))
                .expect("T081 receipt JSON"),
            )
            .expect("write T081 acceptance receipt");
        }
    }
    if verify_sessions {
        if let Some(receipt) = std::env::var_os("CORDIS_T074_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "milestones": {
                        "session-create": browser["sessionUi"]["create"]["body"]["result"]["ok"],
                        "prompt": browser["sessionUi"]["prompt"]["body"]["result"]["ok"],
                        "user": browser["sessionUi"]["rendered"]["prompt"],
                        "stream": browser["sessionUi"]["stream"]["promptObserved"] == true
                            && browser["sessionUi"]["stream"]["promptRpcId"].as_str().is_some()
                            && browser["sessionUi"]["stream"]["socketRequestId"].as_str().is_some()
                            && browser["sessionUi"]["stream"]["streamId"].as_str().is_some()
                            && browser["sessionUi"]["stream"]["decoyRejected"] == true
                            && browser["sessionUi"]["stream"]["deltas"] == json!(["T074 ", "model reply"])
                            && browser["sessionUi"]["stream"]["usage"] == json!({ "inputTokens": 7, "outputTokens": 4, "totalTokens": 11 })
                            && browser["sessionUi"]["stream"]["finish"] == json!({ "kind": "stop" }),
                        "reply": browser["sessionUi"]["rendered"]["reply"],
                        "history": browser["sessionUi"]["history"]["prompt"] == true
                            && browser["sessionUi"]["history"]["reply"] == true,
                        "tree": browser["sessionUi"]["list"]["sessionId"]
                            == browser["sessionUi"]["sessionId"],
                        "mux-close": browser["muxClosed"],
                        "page-close": browser["pageClosed"],
                        "terminal-zero": terminal.live_instances() == 0
                            && terminal.live_context_handles() == 0
                            && terminal.live_generation_handles() == 0
                            && terminal.live_isolate_handles() == 0
                            && terminal.unjoined_actor_threads() == 0,
                    }
                }))
                .expect("T074 receipt JSON"),
            )
            .expect("write T074 acceptance receipt");
        }
        if let Some(receipt) = std::env::var_os("CORDIS_T075_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "prompt-receipt",
                    "sessionId": browser["sessionUi"]["sessionId"],
                    "requestId": browser["sessionUi"]["stream"]["promptRpcId"],
                    "receipt": {
                        "accepted": browser["sessionUi"]["prompt"]["body"]["result"]["value"]["accepted"],
                    },
                    "durableUser": {
                        "requestId": browser["sessionUi"]["stream"]["durablePromptRpcId"],
                        "rendered": browser["sessionUi"]["rendered"]["prompt"],
                        "persistedAfterReload": browser["sessionUi"]["history"]["prompt"],
                    },
                    "assistantReplyObserved": browser["sessionUi"]["rendered"]["reply"],
                    "terminal": {
                        "muxClosed": browser["muxClosed"],
                        "pageClosed": browser["pageClosed"],
                        "instances": terminal.live_instances(),
                        "contextHandles": terminal.live_context_handles(),
                        "generationHandles": terminal.live_generation_handles(),
                        "isolateHandles": terminal.live_isolate_handles(),
                        "unjoinedThreads": terminal.unjoined_actor_threads(),
                    },
                }))
                .expect("T075 receipt JSON"),
            )
            .expect("write T075 acceptance receipt");
        }
        if let Some(receipt) = std::env::var_os("CORDIS_T076_RECEIPT") {
            fs::write(
                receipt,
                serde_json::to_vec_pretty(&json!({
                    "schemaVersion": 1,
                    "stage": "streamed-assistant-reply",
                    "sessionId": browser["sessionUi"]["sessionId"],
                    "requestId": browser["sessionUi"]["stream"]["promptRpcId"],
                    "mux": {
                        "socketRequestId": browser["sessionUi"]["stream"]["socketRequestId"],
                        "streamId": browser["sessionUi"]["stream"]["streamId"],
                        "promptObserved": browser["sessionUi"]["stream"]["promptObserved"],
                        "selectorIdentity": browser["sessionUi"]["stream"]["selectorIdentity"],
                        "candidateDecoyCount": browser["sessionUi"]["stream"]["candidateDecoyCount"],
                        "selectedDecoyCount": browser["sessionUi"]["stream"]["selectedDecoyCount"],
                        "decoyRejected": browser["sessionUi"]["stream"]["decoyRejected"],
                    },
                    "stream": {
                        "deltas": browser["sessionUi"]["stream"]["deltas"],
                        "usage": browser["sessionUi"]["stream"]["usage"],
                        "finish": browser["sessionUi"]["stream"]["finish"],
                    },
                    "durableAssistant": {
                        "messageCount": browser["sessionUi"]["stream"]["assistantMessageCount"],
                        "renderCount": browser["sessionUi"]["rendered"]["replyCount"],
                        "reloadCount": browser["sessionUi"]["history"]["replyCount"],
                    },
                    "terminal": {
                        "muxClosed": browser["muxClosed"],
                        "pageClosed": browser["pageClosed"],
                        "instances": terminal.live_instances(),
                        "contextHandles": terminal.live_context_handles(),
                        "generationHandles": terminal.live_generation_handles(),
                        "isolateHandles": terminal.live_isolate_handles(),
                        "unjoinedThreads": terminal.unjoined_actor_threads(),
                    },
                }))
                .expect("T076 receipt JSON"),
            )
            .expect("write T076 acceptance receipt");
        }
    }
    if let Some(phase) = &restart_phase {
        eprintln!(
            "T073 {phase} pid={} start_ticks={} port={port} preference={} terminal=closed instances=0 context_handles=0 generation_handles=0 isolate_handles=0 unjoined_threads=0",
            std::process::id(),
            process_start_ticks(),
            selected_preference
                .as_deref()
                .expect("T073 selected preference"),
        );
    }
    if verify_host_restart && !restart_read {
        let receipt = restart_receipt
            .as_ref()
            .expect("CORDIS_T073_RECEIPT for restart write phase");
        if let Some(parent) = receipt.parent() {
            fs::create_dir_all(parent).expect("create T073 receipt directory");
        }
        fs::write(
            receipt,
            serde_json::to_vec_pretty(&json!({
                "processId": std::process::id(),
                "processStartTicks": process_start_ticks(),
                "listenerPort": port,
                "launchCredentialDigest": launch_token_digest(&authenticated_url),
                "selectedPreference": selected_preference.expect("T073 selected preference"),
                "runtime": {
                    "fibers": root.runtime_snapshot().fibers().len(),
                    "services": root.runtime_snapshot().services().len(),
                },
                "terminal": {
                    "liveInstances": terminal.live_instances(),
                    "liveContextHandles": terminal.live_context_handles(),
                    "liveGenerationHandles": terminal.live_generation_handles(),
                    "liveIsolateHandles": terminal.live_isolate_handles(),
                    "unjoinedActorThreads": terminal.unjoined_actor_threads(),
                },
            }))
            .expect("T073 terminal receipt JSON"),
        )
        .expect("write T073 terminal receipt");
    }
}
