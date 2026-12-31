//! T060 unchanged DSH WebServer acceptance through public seams.

use deno_core::ModuleSpecifier;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cordis_core::{
    Context, FiberState, Plugin, PreparedChange, PreparedPlugin,
    lifecycle::{PluginFailureKind, UpdateError},
};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8EnvironmentProfile, V8GuestConfig,
    V8PackageModulePlugin,
};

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

fn request(port: u16, method: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "{method} /missing HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn assert_closed(port: u16) {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let error = TcpStream::connect_timeout(&address, Duration::from_secs(5))
        .expect_err("retired WebServer listener must refuse connections");
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires fixed DSH checkout; run through the T060 verifier"]
async fn unchanged_webserver_listens_and_follows_fiber_lifecycle() {
    let checkout = PathBuf::from(std::env::var("CORDIS_T060_DSH_ROOT").unwrap());
    let package_root = checkout.join("packages/host/webserver");
    let package_url = ModuleSpecifier::from_directory_path(package_root).unwrap();
    let host_modules = BTreeMap::from([(
        "@deepseek-ai/cordis".to_owned(),
        ModuleSpecifier::parse("cordis:host").unwrap(),
    )]);
    let before = owned_loopback_listeners();
    let domain = V8CompatibilityDomainId::new("fixture/t060-webserver").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059)
                .with_host_modules(host_modules.clone()),
        )
        .unwrap(),
    );
    let plugin = ForeignPlugin::new("fixture/t060-webserver", executor.clone());
    let package = V8PackageModulePlugin::from_filesystem_package(package_url.to_string())
        .with_config(serde_json::json!({"host": "127.0.0.1", "port": 0}));
    let prepared = Plugin::prepare(
        &plugin,
        V8GuestConfig::package_module_plugin(domain, package),
    )
    .unwrap();
    let root = Context::new();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, prepared))
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    let first_service_occurrence = root
        .runtime_snapshot()
        .services()
        .iter()
        .find(|service| {
            service.service() == "webServer"
                && service.provider() == &fiber.id()
                && service.visible()
        })
        .expect("WebServer published one visible Service occurrence")
        .id()
        .clone();
    let first = owned_loopback_listeners();
    let (&first_inode, &first_port) = first
        .iter()
        .find(|(inode, _)| !before.contains_key(inode))
        .expect("WebServer published one process-owned loopback listener");
    assert!(request(first_port, "GET").starts_with("HTTP/1.1 404"));
    assert!(request(first_port, "HEAD").starts_with("HTTP/1.1 404"));

    fiber.restart().await.unwrap();
    let restarted = owned_loopback_listeners();
    assert!(!restarted.contains_key(&first_inode));
    let (&second_inode, &second_port) = restarted
        .iter()
        .find(|(inode, _)| !before.contains_key(inode))
        .expect("restart published a replacement listener");
    assert_ne!(second_inode, first_inode);
    if second_port != first_port {
        assert_closed(first_port);
    }
    assert!(request(second_port, "GET").starts_with("HTTP/1.1 404"));
    let second_service_occurrence = root
        .runtime_snapshot()
        .services()
        .iter()
        .find(|service| {
            service.service() == "webServer"
                && service.provider() == &fiber.id()
                && service.visible()
        })
        .expect("restart published one visible replacement Service occurrence")
        .id()
        .clone();
    assert_ne!(second_service_occurrence, first_service_occurrence);

    fiber.dispose().await.unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert!(
        !root.runtime_snapshot().services().iter().any(|service| {
            service.service() == "webServer" && service.provider() == &fiber.id()
        })
    );
    assert!(!owned_loopback_listeners().contains_key(&second_inode));
    assert_closed(second_port);
    executor.shutdown().await.unwrap();
    let terminal = executor.snapshot();
    assert_eq!(terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(terminal.live_instances(), 0);
    assert_eq!(terminal.live_isolate_handles(), 0);
    assert_eq!(terminal.unjoined_actor_threads(), 0);

    let shutdown_before = owned_loopback_listeners();
    let shutdown_domain = V8CompatibilityDomainId::new("fixture/t060-webserver-shutdown").unwrap();
    let shutdown_executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            shutdown_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059)
                .with_host_modules(host_modules.clone()),
        )
        .unwrap(),
    );
    let shutdown_plugin =
        ForeignPlugin::new("fixture/t060-webserver-shutdown", shutdown_executor.clone());
    let shutdown_prepared = Plugin::prepare(
        &shutdown_plugin,
        V8GuestConfig::package_module_plugin(
            shutdown_domain,
            V8PackageModulePlugin::from_filesystem_package(package_url.to_string())
                .with_config(serde_json::json!({"host": "127.0.0.1", "port": 0})),
        ),
    )
    .unwrap();
    let shutdown_root = Context::new();
    let shutdown_fiber = shutdown_root
        .spawn(PreparedPlugin::from_input(
            shutdown_plugin,
            shutdown_prepared,
        ))
        .await
        .unwrap();
    let shutdown_listeners = owned_loopback_listeners();
    let (&shutdown_inode, &shutdown_port) = shutdown_listeners
        .iter()
        .find(|(inode, _)| !shutdown_before.contains_key(inode))
        .expect("shutdown scenario published a listener");
    assert!(
        shutdown_root
            .runtime_snapshot()
            .services()
            .iter()
            .any(|service| service.service() == "webServer" && service.visible())
    );
    shutdown_executor.shutdown().await.unwrap();
    let shutdown_listener_closed = !owned_loopback_listeners().contains_key(&shutdown_inode);
    assert!(shutdown_listener_closed);
    assert_closed(shutdown_port);
    let shutdown_service_retired_by_shutdown = !shutdown_root
        .runtime_snapshot()
        .services()
        .iter()
        .any(|service| service.service() == "webServer");
    assert!(shutdown_service_retired_by_shutdown);
    assert_eq!(shutdown_fiber.state(), FiberState::Disposed);
    assert_eq!(shutdown_root.runtime_snapshot().fibers().len(), 1);
    shutdown_fiber.dispose().await.unwrap();
    let shutdown_service_removed_after_dispose = !shutdown_root
        .runtime_snapshot()
        .services()
        .iter()
        .any(|service| service.service() == "webServer");
    assert!(shutdown_service_removed_after_dispose);
    let shutdown_terminal = shutdown_executor.snapshot();
    assert_eq!(shutdown_terminal.terminal(), V8ActorTerminal::Closed);
    assert_eq!(shutdown_terminal.live_instances(), 0);
    assert_eq!(shutdown_terminal.live_isolate_handles(), 0);
    assert_eq!(shutdown_terminal.unjoined_actor_threads(), 0);

    let failure_before = owned_loopback_listeners();
    let failure_domain = V8CompatibilityDomainId::new("fixture/t060-webserver-failure").unwrap();
    let failed = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            failure_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059)
                .with_host_modules(host_modules.clone()),
        )
        .unwrap(),
    );
    let failed_plugin = ForeignPlugin::new("fixture/t060-webserver-failure", failed.clone());
    let active_prepared = Plugin::prepare(
        &failed_plugin,
        V8GuestConfig::package_module_plugin(
            failure_domain.clone(),
            V8PackageModulePlugin::from_filesystem_package(package_url.to_string())
                .with_config(serde_json::json!({"host": "127.0.0.1", "port": 0})),
        ),
    )
    .unwrap();
    let failed_root = Context::new();
    let failed_fiber = failed_root
        .spawn(PreparedPlugin::from_input(failed_plugin, active_prepared))
        .await
        .unwrap();
    let active_failure_listeners = owned_loopback_listeners();
    let (&active_failure_inode, &active_failure_port) = active_failure_listeners
        .iter()
        .find(|(inode, _)| !failure_before.contains_key(inode))
        .expect("failure scenario first published a listener");
    let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let occupied_port = occupied.local_addr().unwrap().port();
    let failed_plugin = ForeignPlugin::new("fixture/t060-webserver-failure", failed.clone());
    let failed_package = V8PackageModulePlugin::from_filesystem_package(package_url.to_string())
        .with_config(serde_json::json!({"host": "127.0.0.1", "port": occupied_port}));
    let failed_prepared = Plugin::prepare(
        &failed_plugin,
        V8GuestConfig::package_module_plugin(failure_domain, failed_package),
    )
    .unwrap();
    let failure = failed_fiber
        .update(PreparedChange::from_input::<ForeignPlugin<V8ActorExecutor>>(failed_prepared))
        .await
        .expect_err("updating to an occupied port must fail during original apply");
    let (failure_stage, failure) = match failure {
        UpdateError::Apply(failure) => ("update-apply", failure),
        failure => panic!("expected post-commit original apply failure: {failure:?}"),
    };
    assert_eq!(failure.kind(), PluginFailureKind::ReturnedError);
    let failure = failure.diagnostic().to_owned();
    assert!(failure.contains("activate"), "{failure}");
    assert!(failure.contains("EADDRINUSE"), "{failure}");
    assert!(failure.contains("address already in use"), "{failure}");
    assert_eq!(failed_fiber.state(), FiberState::Failed);
    let failure_fiber_state = format!("{:?}", failed_fiber.state());
    assert!(
        !failed_root
            .runtime_snapshot()
            .services()
            .iter()
            .any(|service| service.service() == "webServer")
    );
    assert!(!owned_loopback_listeners().contains_key(&active_failure_inode));
    assert_closed(active_failure_port);
    assert_eq!(failed.snapshot().terminal(), V8ActorTerminal::Running);
    failed_fiber.dispose().await.unwrap();
    failed.shutdown().await.unwrap();
    let failure_terminal = format!("{:?}", failed.snapshot().terminal());
    assert_eq!(failure_terminal, "Closed");
    drop(occupied);

    let interrupt_before = owned_loopback_listeners();
    let interrupt_domain =
        V8CompatibilityDomainId::new("fixture/t060-webserver-interrupt").unwrap();
    let interrupted = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            interrupt_domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059)
                .with_host_modules(host_modules),
        )
        .unwrap(),
    );
    let gate = interrupted.block_next_turn_completion();
    let interrupt_root = Context::new();
    let interrupt_plugin =
        ForeignPlugin::new("fixture/t060-webserver-interrupt", interrupted.clone());
    let interrupt_prepared = Plugin::prepare(
        &interrupt_plugin,
        V8GuestConfig::package_module_plugin(
            interrupt_domain,
            V8PackageModulePlugin::from_filesystem_package(package_url.to_string())
                .with_config(serde_json::json!({"host": "127.0.0.1", "port": 0})),
        ),
    )
    .unwrap();
    let spawning = tokio::spawn({
        let interrupt_root = interrupt_root.clone();
        async move {
            interrupt_root
                .spawn(PreparedPlugin::from_input(
                    interrupt_plugin,
                    interrupt_prepared,
                ))
                .await
        }
    });
    gate.wait_entered().await;
    let interrupt_listeners = owned_loopback_listeners();
    let (&interrupt_inode, &interrupt_port) = interrupt_listeners
        .iter()
        .find(|(inode, _)| !interrupt_before.contains_key(inode))
        .expect("hard-interrupt scenario published the real listener");
    let interrupt_service_uncommitted = !interrupt_root
        .runtime_snapshot()
        .services()
        .iter()
        .any(|service| service.service() == "webServer" && service.visible());
    assert!(interrupt_service_uncommitted);
    let interrupting = tokio::spawn({
        let executor = interrupted.clone();
        async move { executor.interrupt().await }
    });
    interrupted.wait_interrupt_claimed_for_test().await;
    gate.release();
    interrupting.await.unwrap().unwrap();
    let interrupt_error = spawning.await.unwrap().unwrap_err().to_string();
    gate.wait_cleaned().await;
    assert!(interrupt_error.contains("interrupted"), "{interrupt_error}");
    interrupted.shutdown().await.unwrap();
    let hard = interrupted.snapshot();
    assert_eq!(hard.terminal(), V8ActorTerminal::Interrupted);
    assert_eq!(hard.live_instances(), 0);
    assert_eq!(hard.live_isolate_handles(), 0);
    assert_eq!(hard.unjoined_actor_threads(), 0);
    assert!(!owned_loopback_listeners().contains_key(&interrupt_inode));
    assert_closed(interrupt_port);
    assert!(
        !interrupt_root
            .runtime_snapshot()
            .services()
            .iter()
            .any(|service| service.service() == "webServer")
    );
    assert_eq!(owned_loopback_listeners(), interrupt_before);

    let receipt = serde_json::json!({
        "dsh_commit": "fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159",
        "failure": {"fiber_state": failure_fiber_state, "message": failure, "stage": failure_stage, "terminal": failure_terminal},
        "hard_interrupt": {"listener_closed": !owned_loopback_listeners().contains_key(&interrupt_inode), "live_instances": hard.live_instances(), "live_isolate_handles": hard.live_isolate_handles(), "service_uncommitted": interrupt_service_uncommitted, "terminal": format!("{:?}", hard.terminal()), "unjoined_actor_threads": hard.unjoined_actor_threads()},
        "host": "127.0.0.1",
        "host_plugin": "@deepseek-ai/dsh-host-webserver",
        "normal_lifecycle": {"actor_shutdown_closed_listener": shutdown_listener_closed, "default_get": 404, "default_head": 404, "disposed": true, "restarted": true, "service": "webServer", "service_retired_by_shutdown": shutdown_service_retired_by_shutdown, "service_removed_after_dispose": shutdown_service_removed_after_dispose, "service_replaced": second_service_occurrence != first_service_occurrence, "shutdown_terminal": format!("{:?}", shutdown_terminal.terminal()), "terminal": format!("{:?}", terminal.terminal())},
        "port": 0,
        "profile": "WebT059",
        "result": "pass"
    });
    let receipt_path = PathBuf::from(std::env::var("CORDIS_T060_RECEIPT").unwrap());
    fs::write(
        receipt_path,
        format!("{}\n", serde_json::to_string_pretty(&receipt).unwrap()),
    )
    .unwrap();
}
