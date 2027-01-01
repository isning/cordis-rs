//! Consolidated integration test suite.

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

mod c_abi_and_core_wasm;
mod cross_backend_contract_invariants;
mod polyglot_conformance_matrix;
mod v8_wasm_bidirectional;
mod wasi_host_passthrough;
mod wasm_sdk_dual_build;
