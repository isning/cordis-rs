//! Consolidated integration test suite `dsh_host_suite`.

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
                #[cfg(feature = "v8")]
                {
                    let exec =
                        cordis_backend_v8::V8ActorExecutor::start().expect("start warmup V8 actor");
                    exec.shutdown().await.expect("shutdown warmup V8 actor");
                }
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

mod dsh_client_boot;
mod dsh_complete_graph;
mod dsh_first_plugin;
mod dsh_host_edges;
mod dsh_static_client;
