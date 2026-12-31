//! Consolidated integration test suite `v8_runtime_suite`.

#[path = "../../../../tests/support/harness.rs"]
mod raw_harness;

pub(crate) mod harness {
    use std::sync::OnceLock;

    pub(crate) use super::raw_harness::*;

    #[cfg(feature = "v8")]
    fn warm_v8_platform_once() {
        static V8_WARMED: OnceLock<()> = OnceLock::new();
        V8_WARMED.get_or_init(|| {
            let rt = super::raw_harness::aux_current_thread_runtime!();
            rt.block_on(async {
                let id =
                    cordis_js_exact_prototype::V8CompatibilityDomainId::new("warmup/v8-platform")
                        .expect("warmup domain id");
                let exec = cordis_js_exact_prototype::V8ActorExecutor::start_compatibility_domain(
                    id,
                    cordis_js_exact_prototype::V8CompatibilityDomainOptions::default(),
                )
                .expect("start warmup V8 domain");
                exec.shutdown().await.expect("shutdown warmup V8 domain");
            });
        });
    }

    #[cfg(not(feature = "v8"))]
    fn warm_v8_platform_once() {}

    pub fn with_serialized_fd_guard<F>(test_name: &'static str, warmup: impl FnOnce(), run: F)
    where
        F: FnOnce(),
    {
        super::raw_harness::with_serialized_fd_guard(
            test_name,
            || {
                warmup();
                warm_v8_platform_once();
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
#[cfg(feature = "v8")]
mod v8_wasm_bidirectional;
mod webcrypto_runtime;

#[path = "../support/runtime_packages.rs"]
pub(crate) mod runtime_packages;
