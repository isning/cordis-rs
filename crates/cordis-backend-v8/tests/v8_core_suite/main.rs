//! Consolidated integration test suite `v8_core_suite`.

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

mod around_next_differential;
mod bail_waterfall_differential;
mod child_registry;
mod child_self_dispose;
mod child_update_replace;
mod component_shapes;
mod config_standard_schema;
mod context_construction;
mod context_differential;
mod context_proxy;
mod error_shapes_differential;
mod event_errors_differential;
mod event_modes_differential;
mod full_public_surface;
mod function_plugin;
pub mod iterator_effects_differential;
mod js_permissions_sandbox;
mod lifecycle_cleanup_differential;
mod listener_routing_differential;
mod mixin_configured_inject;
mod nested_mutation_differential;
mod portable_capability_v8;
mod promise_effects_differential;
mod service_object_identity;
mod service_reentry;
mod service_value_shapes;
mod service_withdrawal_replacement;
mod source_map_diagnostics;
mod v8_actor_lifecycle;
mod v8_domain_lease;
mod virtual_cordis_module;
#[cfg(feature = "node-compat")]
mod websocket_runtime;

#[cfg(feature = "test-support")]
#[path = "../support/retirement_assertions.rs"]
pub(crate) mod retirement_assertions;
