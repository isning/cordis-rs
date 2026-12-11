//! The startup-linked Bun actor calls Core with exact Worker and generation authority.

#![cfg(all(cordis_bun_linked, target_os = "linux"))]

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin, Service};
use cordis_executor::embedded_bun::{
    Domain, Error, ProjectionError, WorkerConfig, WorkerExecutor, WorkerProjections,
};
use cordis_executor::{ForeignHandleError, ForeignPlugin};
use std::io;
use std::sync::{Arc, OnceLock};

struct HostValue(i32);
impl Service for HostValue {
    const NAME: &'static str = "bun-probe-host-value";
}

static PROJECTIONS: OnceLock<Arc<WorkerProjections>> = OnceLock::new();

fn projections() -> &'static Arc<WorkerProjections> {
    PROJECTIONS.get_or_init(Arc::default)
}

extern "C" fn register_worker() -> i32 {
    projections().bind_current_worker().map_or(-4, |()| 0)
}

extern "C" fn read_service(id: i32) -> i32 {
    match projections().try_service::<HostValue>(id) {
        Ok(value) => value.0,
        Err(ProjectionError::Core(ForeignHandleError::StaleGeneration)) => -1,
        Err(ProjectionError::Unavailable(_)) => -2,
        Err(ProjectionError::WrongWorker) => -4,
        Err(_) => -3,
    }
}

#[tokio::test]
async fn bun_worker_uses_core_authority_and_retires_on_rollback_restart_and_dispose() {
    let domain = Arc::new(Domain::start().unwrap());
    assert!(matches!(Domain::start(), Err(Error::DomainInUse)));
    let fixtures = std::env::current_dir()
        .unwrap()
        .join("../../target/bun-fixtures")
        .join(format!("bun-worker-generation-{}", std::process::id()));
    std::fs::create_dir_all(&fixtures).unwrap();
    let fixtures = fixtures.canonicalize().unwrap();
    let fixture = fixtures.join("cordis.mjs");
    let package = fixtures.join("worker-package.mjs");
    std::fs::write(
        &package,
        include_str!("fixtures/embedded_bun/worker-package.mjs"),
    )
    .unwrap();
    let config = |reject| WorkerConfig {
        module: package.clone(),
        config_source: None,
        loader_occurrence: None,
        config: Some(
            serde_json::json!({"expected": 71, "label": "generation 测试", "nested": [1, null], "reject": reject}),
        ),
    };

    std::fs::write(
        fixtures.join("cordis-worker.mjs"),
        include_str!("fixtures/embedded_bun/cordis-worker.mjs"),
    )
    .unwrap();
    let template = include_str!("fixtures/embedded_bun/cordis-fixture.mjs");
    assert!(template.contains("__HOST_SERVICE_PTR__"));
    std::fs::write(
        &fixture,
        template
            .replace(
                "__HOST_SERVICE_PTR__",
                &(read_service as *const ()).addr().to_string(),
            )
            .replace(
                "__HOST_REGISTER_PTR__",
                &(register_worker as *const ()).addr().to_string(),
            ),
    )
    .unwrap();
    for (name, source) in [
        (
            "idle-fixture.mjs",
            include_str!("fixtures/embedded_bun/idle-fixture.mjs"),
        ),
        (
            "embedded-worker-interrupt.mjs",
            include_str!("fixtures/embedded_bun/embedded-worker-interrupt.mjs"),
        ),
        (
            "embedded-worker-spin.cjs",
            include_str!("fixtures/embedded_bun/embedded-worker-spin.cjs"),
        ),
        (
            "embedded-worker-peer.cjs",
            include_str!("fixtures/embedded_bun/embedded-worker-peer.cjs"),
        ),
    ] {
        std::fs::write(fixtures.join(name), source).unwrap();
    }

    domain
        .import(&fixtures.join("embedded-worker-interrupt.mjs"))
        .await
        .unwrap();
    assert_eq!(domain.call_i32(c"stopEmbeddedWorker", 1).await, Ok(1));
    assert_eq!(domain.call_i32(c"pingEmbeddedPeer", 41).await, Ok(42));
    assert_eq!(domain.call_i32(c"stopEmbeddedPeer", 0).await, Ok(1));
    domain.import(&fixture).await.unwrap();

    std::fs::write(fixtures.join("idle-data.txt"), "timer-and-fs").unwrap();
    domain
        .import(&fixtures.join("idle-fixture.mjs"))
        .await
        .unwrap();
    let port: u16 = std::fs::read_to_string(fixtures.join("idle.port"))
        .unwrap()
        .parse()
        .unwrap();
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    check_idle_http(address);

    let root = Context::new();
    let _publication = root.provide(Arc::new(HostValue(71))).unwrap();
    let executor = Arc::new(WorkerExecutor::new(
        domain.clone(),
        projections().clone(),
        c"probeCordisActivate",
        c"probeCordisRetire",
    ));
    let rejected = ForeignPlugin::new("bun-probe/rejected-generation", executor.clone());
    let input = rejected.prepare(config(true)).unwrap();
    let error = root
        .spawn(PreparedPlugin::from_input(rejected, input))
        .await
        .expect_err("rejected Bun activation");
    assert!(
        error
            .to_string()
            .contains("foreign instance activation failed")
    );
    assert_eq!(projections().live_count(), 0);
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(
        domain.call_i32(c"probeCordisRetirementCount", 0).await,
        Ok(1)
    );

    let plugin = ForeignPlugin::new("bun-probe/foreign-generation", executor);
    let input = plugin.prepare(config(false)).unwrap();
    let fiber = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .unwrap();
    let fiber_id = fiber.id();
    let first = domain
        .call_i32(c"probeCordisActiveProjection", 0)
        .await
        .unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(
        domain.call_i32(c"probeCordisReadService", first).await,
        Ok(71)
    );
    assert_eq!(
        domain.call_i32(c"probeCordisReadFromPeer", first).await,
        Ok(-4)
    );
    fiber.restart().await.unwrap();
    assert_eq!(fiber.id(), fiber_id);
    assert_eq!(fiber.state(), FiberState::Active);
    let second = domain
        .call_i32(c"probeCordisActiveProjection", 0)
        .await
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(
        domain.call_i32(c"probeCordisReadService", first).await,
        Ok(-2)
    );
    assert_eq!(
        domain.call_i32(c"probeCordisReadService", second).await,
        Ok(71)
    );
    fiber.dispose().await.unwrap();
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert_eq!(
        domain.call_i32(c"probeCordisReadService", second).await,
        Ok(-2)
    );
    assert_eq!(root.runtime_snapshot().fibers().len(), 1);
    assert_eq!(
        domain.call_i32(c"probeCordisRetirementCount", 0).await,
        Ok(3)
    );
    assert_eq!(projections().live_count(), 0);
    assert_eq!(domain.call_i32(c"probeCordisStopWorker", 0).await, Ok(1));
    drop(fiber);
    drop(_publication);
    drop(root);
    Arc::try_unwrap(domain)
        .ok()
        .expect("Core retired the executor")
        .close()
        .unwrap();
    let closed = std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(1))
        .unwrap_err();
    assert_eq!(closed.kind(), io::ErrorKind::ConnectionRefused);
    Domain::start().unwrap().close().unwrap();
}

fn check_idle_http(address: std::net::SocketAddr) {
    use io::{Read, Write};
    use std::time::Duration;

    let timeout = Duration::from_secs(5);
    let mut socket = std::net::TcpStream::connect_timeout(&address, timeout).unwrap();
    socket.set_read_timeout(Some(timeout)).unwrap();
    socket
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "));
    assert!(response.ends_with("timer-and-fs"));
}
