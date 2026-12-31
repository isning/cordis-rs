#[cfg(test)]
use crate::harness::{self, cordis_test};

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
#[cfg(test)]
use sha2::{Digest, Sha256};

const INVENTORY: &[u8] = include_bytes!("../../../../../docs/research/cordis-rs/dsh-web-inventory.json");

#[cfg(test)]
fn sha256(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

#[cfg(test)]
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

#[cfg(not(target_os = "linux"))]
fn process_start_ticks() -> u64 {
    0
}
#[cfg(target_os = "linux")]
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

#[cfg(not(target_os = "linux"))]
fn owned_loopback_listeners() -> BTreeMap<u64, u16> {
    BTreeMap::new()
}
#[cfg(target_os = "linux")]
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
    fs::create_dir(&path).expect("T067 stage browser-profile: create fresh runtime directory");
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
    child
        .wait()
        .map_err(|error| format!("join timed-out owned process: {error}"))?;
    for reader in [stdout, stderr].into_iter().flatten() {
        reader
            .join()
            .expect("join timed-out process reader")
            .expect("read process output");
    }
    Err(format!(
        "owned process group {pid} timed out and was reaped"
    ))
}

fn run_settings_browser(
    command: Command,
    result_file: &Path,
    timeout: Duration,
) -> Result<Output, String> {
    let output = run_owned_process(command, timeout, true, None)?;
    if !output.status.success() || !result_file.is_file() {
        return Err(format!(
            "owned Settings browser did not complete with evidence: {}",
            output.status
        ));
    }
    Ok(output)
}

#[test]
fn owned_runtime_directory_cleans_success_error_and_unwind() {
    let success = runtime_directory();
    let success_path = success.path().to_path_buf();
    drop(success);
    assert!(!success_path.exists());
    let error_path = std::cell::RefCell::new(None);
    let result: Result<(), &'static str> = {
        let runtime = runtime_directory();
        error_path.replace(Some(runtime.path().to_path_buf()));
        Err("controlled error")
    };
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

#[cfg(test)]
cordis_test! {
    timeout_ms = 60_000,
async fn unchanged_web_profile_serves_the_original_client_bundles() {
    if std::env::var_os("CORDIS_T067_DSH_ROOT").is_none() { return; }
    run_unchanged_web_profile().await;
}
}

async fn restart_stage_composition(
    executor: &V8ActorExecutor,
    load: &cordis_loader::ManagedLoad,
    catalog: &cordis_loader::package_catalog::PreparedTargetCatalog,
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
            cordis_loader::ManagedStartupState::Active
            | cordis_loader::ManagedStartupState::Pending => {
                let entry = load
                    .entry(id)
                    .unwrap_or_else(|| panic!("T082 row {name} lost its occurrence"));
                match entry.state() {
                    Some(FiberState::Active) => {
                        ("active", "lifecycle-settlement", serde_json::Value::Null)
                    }
                    Some(FiberState::Pending) => (
                        "pending",
                        "lifecycle-settlement",
                        json!("Loader occurrence is waiting for required Services"),
                    ),
                    state => panic!("T082 row {name} did not settle: {state:?}"),
                }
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

fn has_id(value: &serde_json::Value) -> bool {
    value.as_str().is_some_and(|id| !id.is_empty())
}
