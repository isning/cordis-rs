//! Layer-3 cross-backend conformance test binary (`[[test]] name = "conformance"`).
//!
//! Runs the defaultless [`BackendConformanceDriver`] thin-waist contract and
//! orthogonal capability sub-traits across all 6 execution backends
//! ([`StaticDriver`], [`StabbyV4Driver`], [`CAbiV1Driver`],
//! [`WasmComponent040Driver`], [`V8Driver`], and [`EmbeddedBunDriver`]) under
//! `cordis_test!` (dual `worker_threads(1)` / `worker_threads(2)` passes,
//! deadlock watchdog, and `FdLeakGuard` zero-FD-delta postcondition).

#[path = "../../../../tests/support/fixtures.rs"]
pub(crate) mod fixtures;

#[path = "../../../../tests/support/harness.rs"]
mod raw_test_harness;

pub(crate) mod harness {
    use std::sync::OnceLock;

    pub use super::raw_test_harness::*;

    fn warm_runtime_globals_once() {
        static GLOBALS_WARMED: OnceLock<()> = OnceLock::new();
        GLOBALS_WARMED.get_or_init(|| {
            let rt = super::raw_test_harness::aux_current_thread_runtime!();
            rt.block_on(async {
                let exec =
                    cordis_backend_v8::V8ActorExecutor::start().expect("start warmup V8 actor");
                exec.shutdown().await.expect("shutdown warmup V8 actor");
            });
        });
    }

    pub fn with_serialized_fd_guard<F>(test_name: &'static str, warmup: impl FnOnce(), run: F)
    where
        F: FnOnce(),
    {
        super::raw_test_harness::with_serialized_fd_guard(
            test_name,
            || {
                warmup();
                warm_runtime_globals_once();
            },
            run,
        );
    }
}

#[path = "../support/conformance_driver.rs"]
mod conformance_driver;

mod around_waterfall;
#[cfg(target_os = "linux")]
mod bun_driver;
mod c_abi_driver;
mod event_and_prefix;
mod full_codecs_and_zero_copy;
mod isolation_and_caller_tls;
mod lifecycle_and_era;
mod service_and_status;
mod stabby_driver;
mod static_driver;
mod stream_pipeline;
mod v8_driver;
mod wasm_driver;

mod static_rust {
    use super::conformance_driver::BackendConformanceDriver;
    use super::harness::{self, cordis_test};
    use super::static_driver::StaticDriver;
    use super::{lifecycle_and_era, service_and_status};

    cordis_test!(
        timeout_ms = 60_000,
        async fn lifecycle_and_era_conformance() {
            let driver = StaticDriver::new();
            assert_eq!(driver.backend_name(), "static");
            lifecycle_and_era::run_lifecycle_and_era_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 60_000,
        async fn service_and_15_status_bijection_conformance() {
            let driver = StaticDriver::new();
            service_and_status::run_service_and_status_suite(&driver).await;
        }
    );
}

mod stabby_v4 {
    use super::conformance_driver::BackendConformanceDriver;
    use super::harness::{self, cordis_test};
    use super::stabby_driver::StabbyV4Driver;
    use super::{
        around_waterfall, event_and_prefix, full_codecs_and_zero_copy, isolation_and_caller_tls,
        lifecycle_and_era, service_and_status, stream_pipeline,
    };

    cordis_test!(
        timeout_ms = 180_000,
        async fn lifecycle_and_era_conformance() {
            let driver = StabbyV4Driver::new();
            assert_eq!(driver.backend_name(), "stabby-v4");
            lifecycle_and_era::run_lifecycle_and_era_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn service_and_15_status_bijection_conformance() {
            let driver = StabbyV4Driver::new();
            service_and_status::run_service_and_status_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn full_codecs_and_zero_copy_alignment_conformance() {
            let driver = StabbyV4Driver::new();
            full_codecs_and_zero_copy::run_full_codecs_suite(&driver).await;
            full_codecs_and_zero_copy::run_zero_copy_alignment_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn event_listener_and_prefix_conformance() {
            let driver = StabbyV4Driver::new();
            event_and_prefix::run_event_and_prefix_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn around_waterfall_conformance() {
            let driver = StabbyV4Driver::new();
            around_waterfall::run_around_waterfall_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn stream_backpressure_and_transfer_rollback_conformance() {
            let driver = StabbyV4Driver::new();
            stream_pipeline::run_stream_conformance_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn isolation_and_caller_tls_conformance() {
            let driver = StabbyV4Driver::new();
            isolation_and_caller_tls::run_isolation_and_caller_tls_suite(&driver).await;
        }
    );
}

mod c_abi_v1 {
    use super::c_abi_driver::CAbiV1Driver;
    use super::conformance_driver::BackendConformanceDriver;
    use super::harness::{self, cordis_test};
    use super::{lifecycle_and_era, service_and_status};

    cordis_test!(
        timeout_ms = 180_000,
        async fn lifecycle_and_era_conformance() {
            let driver = CAbiV1Driver::new();
            assert_eq!(driver.backend_name(), "c-abi-v1");
            lifecycle_and_era::run_lifecycle_and_era_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn service_and_15_status_bijection_conformance() {
            let driver = CAbiV1Driver::new();
            service_and_status::run_service_and_status_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn unsupported_codecs_and_unexposed_opcodes_fail_closed() {
            let driver = CAbiV1Driver::new();
            driver.verify_unsupported_capabilities_fail_closed().await;
        }
    );
}

mod wasm_040 {
    use super::conformance_driver::BackendConformanceDriver;
    use super::harness::{self, cordis_test};
    use super::wasm_driver::WasmComponent040Driver;
    use super::{
        event_and_prefix, full_codecs_and_zero_copy, isolation_and_caller_tls, lifecycle_and_era,
        service_and_status, stream_pipeline,
    };

    cordis_test!(
        timeout_ms = 60_000,
        async fn lifecycle_and_era_conformance() {
            let driver = WasmComponent040Driver::new();
            assert_eq!(driver.backend_name(), "wasm-0.4.0");
            lifecycle_and_era::run_lifecycle_and_era_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 60_000,
        async fn service_and_15_status_bijection_conformance() {
            let driver = WasmComponent040Driver::new();
            service_and_status::run_service_and_status_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 60_000,
        async fn full_codecs_conformance() {
            let driver = WasmComponent040Driver::new();
            full_codecs_and_zero_copy::run_full_codecs_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 60_000,
        async fn event_listener_and_prefix_conformance() {
            let driver = WasmComponent040Driver::new();
            event_and_prefix::run_event_and_prefix_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 60_000,
        async fn stream_backpressure_and_transfer_rollback_conformance() {
            let driver = WasmComponent040Driver::new();
            stream_pipeline::run_stream_conformance_suite(&driver).await;
        }
    );

    cordis_test!(
        timeout_ms = 60_000,
        async fn isolation_and_caller_tls_conformance() {
            let driver = WasmComponent040Driver::new();
            isolation_and_caller_tls::run_isolation_and_caller_tls_suite(&driver).await;
        }
    );
}

mod v8_js {
    use super::conformance_driver::BackendConformanceDriver;
    use super::harness::{self, cordis_test};
    use super::v8_driver::V8Driver;
    use super::{lifecycle_and_era, service_and_status};

    cordis_test!(
        timeout_ms = 180_000,
        async fn lifecycle_and_era_conformance() {
            let driver = V8Driver::new();
            assert_eq!(driver.backend_name(), "v8");
            lifecycle_and_era::run_lifecycle_and_era_suite(&driver).await;
            driver.shutdown().await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn service_and_15_status_bijection_conformance() {
            let driver = V8Driver::new();
            service_and_status::run_service_and_status_suite(&driver).await;
            driver.shutdown().await;
        }
    );
}

#[cfg(target_os = "linux")]
mod embedded_bun {
    use super::bun_driver::EmbeddedBunDriver;
    use super::conformance_driver::BackendConformanceDriver;
    use super::harness::{self, cordis_test};
    use super::{lifecycle_and_era, service_and_status};

    cordis_test!(
        timeout_ms = 180_000,
        async fn lifecycle_and_era_conformance() {
            let driver = EmbeddedBunDriver::new();
            assert_eq!(driver.backend_name(), "embedded-bun");
            lifecycle_and_era::run_lifecycle_and_era_suite(&driver).await;
            driver.shutdown().await;
        }
    );

    cordis_test!(
        timeout_ms = 180_000,
        async fn service_and_15_status_bijection_conformance() {
            let driver = EmbeddedBunDriver::new();
            service_and_status::run_service_and_status_suite(&driver).await;
            driver.shutdown().await;
        }
    );
}
