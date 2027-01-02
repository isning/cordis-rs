//! Integration and contract suite for `cordis_backend_bun::embedded_bun`:
//! - `WorkerConfig` 4-field perturbation & preparation validation table
//! - Unlinked `Domain` / `Vm` fail-closed `LibraryUnavailable` contract
//! - Unsigned C-FFI `WorkerProjections` (`lookup_service`, `provide_service`,
//!   `set_service`, `root_service`, `wait_child`, `registry_identity_live`)
//! - Startup-linked Bun Worker lifecycle, `TempDir` hygiene, and `Bun.plugin`
//!   private bridge isolation when `cordis_bun_linked` is active.

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

use cordis_backend_bun::embedded_bun::{
    BunServiceLookupTag, BunServicePublishStatus, BunServiceSetStatus, Domain, Error, WorkerConfig,
    WorkerError, WorkerExecutor, WorkerProjections,
};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_foreign::{ForeignInstance, ForeignPlugin, PluginExecutor, RuntimeDomain};
use serde_json::json;
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::Arc;

// =============================================================================
// 1. `WorkerConfig` 4-Field Perturbation Table & Unlinked Fail-Closed Contract
// =============================================================================

struct WorkerConfigCase {
    name: &'static str,
    module: PathBuf,
    config: Option<serde_json::Value>,
    config_source: Option<Arc<serde_json::Value>>,
    loader_occurrence: Option<String>,
    expect_ok: bool,
}

#[test]
fn worker_config_four_field_perturbation_and_absolute_utf8_validation_table() {
    harness::with_serialized_fd_guard(
        "worker_config_perturbation",
        || drop(tempfile::tempdir()),
        || {
            let temp = tempfile::tempdir().expect("tempdir");
            let abs_module = temp.path().join("pkg/index.mjs");

            let mut cases = vec![
                WorkerConfigCase {
                    name: "minimal_absolute_module_only",
                    module: abs_module.clone(),
                    config: None,
                    config_source: None,
                    loader_occurrence: None,
                    expect_ok: true,
                },
                WorkerConfigCase {
                    name: "with_config_payload_perturbed",
                    module: abs_module.clone(),
                    config: Some(json!({"port": 8080, "nested": [true, "ok"]})),
                    config_source: None,
                    loader_occurrence: None,
                    expect_ok: true,
                },
                WorkerConfigCase {
                    name: "with_config_source_adapter_perturbed",
                    module: abs_module.clone(),
                    config: None,
                    config_source: Some(Arc::new(json!({"base": "/srv/pkg"}))),
                    loader_occurrence: None,
                    expect_ok: true,
                },
                WorkerConfigCase {
                    name: "with_loader_occurrence_perturbed",
                    module: abs_module.clone(),
                    config: None,
                    config_source: None,
                    loader_occurrence: Some("entry-occurrence-1".into()),
                    expect_ok: true,
                },
                WorkerConfigCase {
                    name: "all_four_fields_populated",
                    module: abs_module,
                    config: Some(json!({"active": true})),
                    config_source: Some(Arc::new(json!({"base": "/srv/pkg"}))),
                    loader_occurrence: Some("entry-occurrence-2".into()),
                    expect_ok: true,
                },
                WorkerConfigCase {
                    name: "relative_module_path_rejected_fail_closed",
                    module: PathBuf::from("relative/worker-package.mjs"),
                    config: None,
                    config_source: None,
                    loader_occurrence: None,
                    expect_ok: false,
                },
                WorkerConfigCase {
                    name: "empty_module_path_rejected_fail_closed",
                    module: PathBuf::new(),
                    config: None,
                    config_source: None,
                    loader_occurrence: None,
                    expect_ok: false,
                },
            ];

            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;
                cases.push(WorkerConfigCase {
                    name: "non_utf8_absolute_unix_path_rejected_fail_closed",
                    module: PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', 0xff, b'a'])),
                    config: None,
                    config_source: None,
                    loader_occurrence: None,
                    expect_ok: false,
                });
            }

            // Build a dummy `WorkerExecutor` when unlinked by exercising `PluginExecutor::prepare`
            // via a helper only when a `Domain` exists, or verify unlinked `Domain` fail-closed surface.
            #[cfg(not(cordis_bun_linked))]
            {
                assert_eq!(Domain::start().err(), Some(Error::LibraryUnavailable));
                for case in cases {
                    let cfg = WorkerConfig {
                        module: case.module,
                        config: case.config,
                        config_source: case.config_source,
                        loader_occurrence: case.loader_occurrence,
                    };
                    let is_valid = cfg.module.is_absolute() && cfg.module.to_str().is_some();
                    assert_eq!(is_valid, case.expect_ok, "case={}", case.name);
                }
            }
            #[cfg(cordis_bun_linked)]
            {
                let domain = Arc::new(Domain::start().expect("linked Bun domain"));
                let projections = Arc::new(WorkerProjections::default());
                let executor = WorkerExecutor::new(domain.clone(), projections, c"act", c"ret");
                for case in cases {
                    let res = executor.prepare(WorkerConfig {
                        module: case.module,
                        config: case.config,
                        config_source: case.config_source,
                        loader_occurrence: case.loader_occurrence,
                    });
                    assert_eq!(res.is_ok(), case.expect_ok, "case={}", case.name);
                    if !case.expect_ok {
                        assert!(matches!(res, Err(WorkerError::InvalidModule)));
                    }
                }
                Arc::try_unwrap(domain).ok().unwrap().close().unwrap();
            }
        },
    );
}

#[cfg(not(cordis_bun_linked))]
cordis_test!(
    async fn unlinked_bun_domain_methods_fail_closed_with_library_unavailable() {
        assert_eq!(
            Domain::start_async().await.err(),
            Some(Error::LibraryUnavailable)
        );
        assert_eq!(
            <Domain as RuntimeDomain>::start_async().await.err(),
            Some(Error::LibraryUnavailable)
        );
        let _ = (
            WorkerError::InvalidModule,
            WorkerExecutor::new,
            <ForeignPlugin<WorkerExecutor> as Plugin>::prepare,
            PreparedPlugin::from_input::<ForeignPlugin<WorkerExecutor>>,
            <cordis_backend_bun::embedded_bun::WorkerInstance as ForeignInstance>::close,
            <WorkerExecutor as PluginExecutor>::prepare,
        );
    }
);

cordis_test!(
    async fn unsigned_service_projection_c_ffi_tags_and_high_bit_tokens_roundtrip() {
        let root = Context::new();
        let projections = Arc::new(WorkerProjections::default());

        struct ProjExec(
            Arc<WorkerProjections>,
            Arc<parking_lot::Mutex<Vec<cordis_backend_bun::embedded_bun::Projection>>>,
        );
        struct ProjInst(
            Arc<WorkerProjections>,
            Arc<parking_lot::Mutex<Vec<cordis_backend_bun::embedded_bun::Projection>>>,
        );
        impl ForeignInstance for ProjInst {
            type Error = cordis_backend_bun::embedded_bun::ProjectionError;
            fn activate(
                &mut self,
                ctx: cordis_foreign::ForeignContext,
            ) -> cordis_foreign::ExecutorFuture<'_, Result<(), Self::Error>> {
                Box::pin(async move {
                    self.1.lock().push(self.0.project(ctx)?);
                    Ok(())
                })
            }
            fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
                Box::pin(async { Ok(()) })
            }
        }
        impl PluginExecutor for ProjExec {
            type Config = ();
            type Definition = ();
            type Instance = ProjInst;
            type Error = cordis_backend_bun::embedded_bun::ProjectionError;
            fn prepare(&self, (): ()) -> Result<(), Self::Error> {
                Ok(())
            }
            fn instantiate(
                &self,
                (): (),
            ) -> cordis_foreign::ExecutorFuture<'_, Result<Self::Instance, Self::Error>>
            {
                Box::pin(async move { Ok(ProjInst(Arc::clone(&self.0), Arc::clone(&self.1))) })
            }
        }

        let held = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let plugin = ForeignPlugin::new(
            "bun/unsigned-svc-probe",
            Arc::new(ProjExec(Arc::clone(&projections), Arc::clone(&held))),
        );
        let input = plugin.prepare(()).unwrap();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let proj_id = held.lock()[0].id();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let table = Arc::clone(&projections);
        let join = std::thread::spawn(move || {
            table.bind_current_worker().expect("bind worker");
            let svc = CString::new("bun.highbit.svc").unwrap();

            // Lookup before provide -> `(Unavailable = 0, 0)`.
            let miss = unsafe { WorkerProjections::lookup_service(proj_id, svc.as_ptr(), 0) };
            assert_eq!((miss >> 32) as u8, BunServiceLookupTag::Unavailable as u8);
            assert_eq!(miss as u32, 0);

            // Token `0` rejected; high-bit unsigned token `0x8000_0077` (`> i32::MAX`) succeeds!
            assert_eq!(
                unsafe { WorkerProjections::provide_service(proj_id, svc.as_ptr(), 0) },
                BunServicePublishStatus::StaleOrInvalid as u8
            );
            let high_tok = 0x8000_0077_u32;
            assert_eq!(
                unsafe { WorkerProjections::provide_service(proj_id, svc.as_ptr(), high_tok) },
                BunServicePublishStatus::Ok as u8
            );
            assert_eq!(
                unsafe { WorkerProjections::provide_service(proj_id, svc.as_ptr(), high_tok) },
                BunServicePublishStatus::DuplicatePublication as u8
            );

            let hit = unsafe { WorkerProjections::lookup_service(proj_id, svc.as_ptr(), 1) };
            assert_eq!((hit >> 32) as u8, BunServiceLookupTag::Found as u8);
            assert_eq!(hit as u32, high_tok);

            let next_tok = u32::MAX;
            assert_eq!(
                unsafe { WorkerProjections::set_service(proj_id, svc.as_ptr(), next_tok) },
                BunServiceSetStatus::Ok as u8
            );
            let hit2 = unsafe { WorkerProjections::lookup_service(proj_id, svc.as_ptr(), 1) };
            assert_eq!((hit2 >> 32) as u8, BunServiceLookupTag::Found as u8);
            assert_eq!(hit2 as u32, u32::MAX);

            let _ = tx.send(());
        });
        rx.await.unwrap();
        join.join().unwrap();

        held.lock().clear();
        fiber.dispose().await.unwrap();
        assert_eq!(projections.live_count(), 0);
    }
);

// =============================================================================
// 2. Startup-Linked Bun Actor & Private `Bun.plugin` Bridge Conformance
// =============================================================================

#[cfg(all(cordis_bun_linked, target_os = "linux"))]
mod linked_runtime {
    use super::*;
    use cordis_backend_bun::embedded_bun::ProjectionError;
    use cordis_core::{FiberState, Service};
    use cordis_foreign::ForeignHandleError;
    use std::io;
    use std::sync::OnceLock;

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

    cordis_test!(
        timeout_ms = 120_000,
        async fn bun_worker_uses_core_authority_and_retires_on_rollback_restart_and_dispose() {
            let domain = Arc::new(Domain::start().unwrap());
            assert!(matches!(Domain::start(), Err(Error::DomainInUse)));
            let temp_fixtures = tempfile::tempdir().expect("isolated Bun fixture tempdir");
            let fixtures = temp_fixtures.path().canonicalize().unwrap();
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
                    json!({"expected": 71, "label": "generation 测试", "nested": [1, null], "reject": reject}),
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
            let closed =
                std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(1))
                    .unwrap_err();
            assert_eq!(closed.kind(), io::ErrorKind::ConnectionRefused);
            Domain::start().unwrap().close().unwrap();
        }
    );
}
