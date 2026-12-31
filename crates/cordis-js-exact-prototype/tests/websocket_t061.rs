//! T061 real Connection and Event traffic through unchanged pinned DSH packages.

use deno_core::ModuleSpecifier;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cordis_core::{Context, FiberHandle, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8EnvironmentProfile, V8GuestConfig,
    V8PackageModulePlugin,
};

const EVENT_STREAM_ID: &str = "events";

#[cfg(not(target_os = "linux"))]
fn owned_loopback_listeners() -> BTreeMap<u64, u16> {
    BTreeMap::new()
}

#[cfg(target_os = "linux")]
fn owned_loopback_listeners() -> BTreeMap<u64, u16> {
    let owned = fs::read_dir("/proc/self/fd")
        .expect("T061 stage listener-observation: read process descriptors")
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
        .expect("T061 stage listener-observation: read TCP table")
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

fn runtime_directory() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock follows Unix epoch")
        .as_nanos();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/t061-runtime")
        .join(format!("{}-{nonce}", std::process::id()));
    fs::create_dir_all(&path)
        .expect("T061 stage profile: create workspace-local runtime directory");
    path
}

async fn spawn_package(
    root: &Context,
    executor: &Arc<V8ActorExecutor>,
    domain: &V8CompatibilityDomainId,
    name: &str,
    package: &Path,
    config: Value,
) -> FiberHandle {
    let package_url = ModuleSpecifier::from_directory_path(package).unwrap_or_else(|()| {
        panic!(
            "T061 stage package-resolution: invalid path {}",
            package.display()
        )
    });
    let plugin = ForeignPlugin::new(name, executor.clone());
    let input = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(
            domain.clone(),
            V8PackageModulePlugin::from_filesystem_package(package_url.to_string())
                .with_config(config),
        ),
    )
    .unwrap_or_else(|error| panic!("T061 stage package-prepare ({name}): {error:#}"));
    tokio::time::timeout(
        Duration::from_secs(10),
        root.spawn(PreparedPlugin::from_input(plugin, input)),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "T061 stage package-activate ({name}) timed out: {:?}",
            executor.snapshot()
        )
    })
    .unwrap_or_else(|error| panic!("T061 stage package-activate ({name}): {error:#}"))
}

fn exchange_operator(port: u16, authenticated_url: &str) -> String {
    let origin = format!("http://127.0.0.1:{port}");
    let target = authenticated_url
        .strip_prefix(&origin)
        .expect("T061 stage authentication: observer returned the active listener origin");
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .expect("T061 stage authentication: connect to original /connect route");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set authentication read timeout");
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    )
    .expect("T061 stage authentication: write /connect request");
    stream
        .shutdown(Shutdown::Write)
        .expect("T061 stage authentication: finish request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("T061 stage authentication: read /connect response");
    assert!(
        response.starts_with("HTTP/1.1 302"),
        "T061 stage authentication: expected original 302 exchange"
    );
    response
        .lines()
        .find_map(|line| {
            line.strip_prefix("Set-Cookie: ")
                .or_else(|| line.strip_prefix("set-cookie: "))
                .and_then(|value| value.split(';').next())
                .map(str::to_owned)
        })
        .expect("T061 stage authentication: original exchange omitted its operator cookie")
}

fn websocket(port: u16, cookie: &str) -> TcpStream {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).expect("T061 stage websocket-upgrade: connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set WebSocket read timeout");
    write!(
        stream,
        "GET /api/remote.mux HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nCookie: {cookie}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: AAECAwQFBgcICQoLDA0ODw==\r\n\r\n"
    )
    .expect("T061 stage websocket-upgrade: write request");
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        let mut byte = [0_u8; 1];
        stream
            .read_exact(&mut byte)
            .expect("T061 stage websocket-upgrade: read response");
        response.push(byte[0]);
    }
    let response = std::str::from_utf8(&response)
        .expect("T061 stage websocket-upgrade: response is HTTP text");
    assert!(
        response.starts_with("HTTP/1.1 101"),
        "T061 stage websocket-upgrade: expected original 101"
    );
    stream
}

fn send_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) {
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        length @ 0..=125 => frame.push(0x80 | length as u8),
        length @ 126..=65535 => {
            frame.push(0x80 | 126);
            frame.extend((length as u16).to_be_bytes());
        }
        length => {
            frame.push(0x80 | 127);
            frame.extend((length as u64).to_be_bytes());
        }
    }
    let mask = [1_u8, 2, 3, 4];
    frame.extend(mask);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % mask.len()]),
    );
    stream
        .write_all(&frame)
        .expect("T061 stage websocket-frame: write masked client frame");
}

fn read_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut header = [0_u8; 2];
    stream
        .read_exact(&mut header)
        .expect("T061 stage websocket-frame: read header");
    assert_eq!(
        header[0] & 0x80,
        0x80,
        "T061 requires complete server frames"
    );
    assert_eq!(header[1] & 0x80, 0, "server frames must be unmasked");
    let length = match header[1] & 0x7f {
        length @ 0..=125 => u64::from(length),
        126 => {
            let mut bytes = [0_u8; 2];
            stream
                .read_exact(&mut bytes)
                .expect("T061 stage websocket-frame: read 16-bit length");
            u64::from(u16::from_be_bytes(bytes))
        }
        127 => {
            let mut bytes = [0_u8; 8];
            stream
                .read_exact(&mut bytes)
                .expect("T061 stage websocket-frame: read 64-bit length");
            u64::from_be_bytes(bytes)
        }
        _ => unreachable!(),
    };
    let length = usize::try_from(length).expect("WebSocket payload fits this process");
    let mut payload = vec![0; length];
    stream
        .read_exact(&mut payload)
        .expect("T061 stage websocket-frame: read payload");
    (header[0] & 0x0f, payload)
}

fn send_json(stream: &mut TcpStream, value: Value) {
    send_frame(
        stream,
        0x1,
        &serde_json::to_vec(&value).expect("T061 client frame is JSON"),
    );
}

fn next_json(stream: &mut TcpStream) -> Value {
    loop {
        let (opcode, payload) = read_frame(stream);
        match opcode {
            0x1 => {
                return serde_json::from_slice(&payload)
                    .expect("T061 stage event-stream: original server frame is JSON");
            }
            0x9 => send_frame(stream, 0xA, &payload),
            0x8 => panic!("T061 stage event-stream: socket closed before expected event"),
            other => panic!("T061 stage event-stream: unexpected opcode {other}"),
        }
    }
}

fn close_websocket(stream: &mut TcpStream) {
    send_frame(stream, 0x8, &1000_u16.to_be_bytes());
    loop {
        let (opcode, payload) = read_frame(stream);
        match opcode {
            0x8 => {
                assert!(
                    payload.is_empty() || payload.starts_with(&1000_u16.to_be_bytes()),
                    "T061 stage websocket-close: unexpected close payload {payload:?}"
                );
                return;
            }
            0x9 => send_frame(stream, 0xA, &payload),
            _ => {}
        }
    }
}

fn assert_closed(port: u16) {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let error = TcpStream::connect_timeout(&address, Duration::from_secs(5))
        .expect_err("T061 terminal listener remained reachable");
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires fixed DSH checkout; run through the T061 verifier"]
async fn unchanged_connection_and_event_path_establishes_delivers_and_closes() {
    let checkout = PathBuf::from(std::env::var("CORDIS_T061_DSH_ROOT").unwrap());
    let runtime = runtime_directory();
    let auth_url_path = runtime.join("authenticated-url");
    let before = owned_loopback_listeners();
    let domain = V8CompatibilityDomainId::new("dsh/t061-connection-events").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059)
                .with_host_modules(BTreeMap::from([(
                    "@deepseek-ai/cordis".to_owned(),
                    ModuleSpecifier::parse("cordis:host").unwrap(),
                )])),
        )
        .unwrap(),
    );
    let root = Context::new();
    let mut fibers = Vec::new();
    for (name, path, config) in [
        (
            "dsh/credentials-local",
            checkout.join("packages/credentials/credentials-local"),
            json!({"path": runtime.join("credentials.yaml"), "watch": false}),
        ),
        (
            "dsh/webserver",
            checkout.join("packages/host/webserver"),
            json!({"host": "127.0.0.1", "port": 0}),
        ),
        (
            "dsh/connection",
            checkout.join("packages/client/connection"),
            json!({}),
        ),
        (
            "dsh/typert-registry",
            checkout.join("packages/typert/registry"),
            json!({}),
        ),
        (
            "dsh/remote-access",
            checkout.join("packages/api/remote-access"),
            json!({}),
        ),
        (
            "dsh/gateway",
            checkout.join("packages/api/gateway"),
            json!({"websocketHeartbeatIntervalMs": 60000, "websocketCompression": "none"}),
        ),
        (
            "dsh/api-remotes",
            checkout.join("packages/api/remotes"),
            json!({}),
        ),
        (
            "fixture/connection-observer",
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/scenarios/t061-connection-observer"),
            json!({"outputPath": auth_url_path}),
        ),
    ] {
        fibers.push(spawn_package(&root, &executor, &domain, name, &path, config).await);
    }
    assert!(
        fibers
            .iter()
            .all(|fiber| fiber.state() == FiberState::Active),
        "T061 stage graph-activation: every unchanged package is active"
    );
    for service in [
        "credentials",
        "webServer",
        "connection",
        "typert",
        "remoteAccess",
        "typertGateway",
    ] {
        assert!(
            root.runtime_snapshot()
                .services()
                .iter()
                .any(|entry| entry.service() == service && entry.visible()),
            "T061 stage graph-activation: missing visible {service} service"
        );
    }
    let authenticated_url = fs::read_to_string(&auth_url_path)
        .expect("T061 stage authentication: observer produced authenticated URL");
    let port = authenticated_url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|tail| tail.split('/').next())
        .and_then(|port| port.parse::<u16>().ok())
        .expect("T061 stage authentication: URL carries listener port");
    let (&listener_inode, _) = owned_loopback_listeners()
        .iter()
        .find(|(inode, candidate)| !before.contains_key(inode) && **candidate == port)
        .expect("T061 stage graph-activation: unchanged WebServer opened listener");
    let cookie = exchange_operator(port, &authenticated_url);
    let mut socket = websocket(port, &cookie);
    send_json(
        &mut socket,
        json!({
            "type": "open",
            "streamId": EVENT_STREAM_ID,
            "endpoint": "$events",
            "payload": {"args": {}}
        }),
    );
    let ready = next_json(&mut socket);
    assert_eq!(ready["type"], "item");
    assert_eq!(ready["streamId"], EVENT_STREAM_ID);
    assert_eq!(ready["value"]["type"], "ready");
    assert!(
        ready["value"]["clientId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "T061 stage event-ready: original Gateway omitted client identity"
    );

    fibers.push(
        spawn_package(
            &root,
            &executor,
            &domain,
            "dsh/commands",
            &checkout.join("packages/interaction/commands"),
            json!({}),
        )
        .await,
    );
    fibers.push(
        spawn_package(
            &root,
            &executor,
            &domain,
            "dsh/command-feedback",
            &checkout.join("packages/feedback/command-feedback"),
            json!({}),
        )
        .await,
    );
    let changed = next_json(&mut socket);
    assert_eq!(changed["type"], "item");
    assert_eq!(changed["streamId"], EVENT_STREAM_ID);
    assert_eq!(changed["value"]["type"], "emit");
    assert_eq!(changed["value"]["event"], "commands/change");
    assert_eq!(changed["value"]["args"], json!([]));

    close_websocket(&mut socket);
    socket
        .shutdown(Shutdown::Both)
        .expect("T061 stage websocket-close: close TCP handle");

    for fiber in fibers.iter().rev() {
        tokio::time::timeout(Duration::from_secs(10), fiber.dispose())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "T061 terminal dispose timed out for {}: actor={:?} runtime={:?}",
                    fiber.name(),
                    executor.snapshot(),
                    root.runtime_snapshot(),
                )
            })
            .expect("T061 terminal dispose: reverse-order Fiber cleanup");
    }
    assert!(
        fibers
            .iter()
            .all(|fiber| fiber.state() == FiberState::Disposed),
        "T061 terminal dispose: all package Fibers disposed"
    );
    assert!(
        !owned_loopback_listeners().contains_key(&listener_inode),
        "T061 terminal dispose: original listener inode remained open"
    );
    assert_closed(port);

    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);
}
