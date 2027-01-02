//! Consolidated integration test suite `v8_runtime_suite`.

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
mod actor_performance;
mod environment_profile;
mod filesystem_runtime;
mod http_runtime;
mod loader_guest_config;
mod node_profile;
mod package_graph_runtime;
pub mod portable_event_v8;
mod portable_v8;
mod portable_v8_provider;
pub mod rust_provider_v8_consumer;
mod v8_isolation_and_handles;
mod v8_park_lifecycle;
pub mod v8_provider_rust_consumer;
mod webcrypto_runtime;

#[path = "../support/runtime_packages.rs"]
pub mod runtime_packages;
