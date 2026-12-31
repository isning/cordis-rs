//! Consolidated integration test suite `v8_core_suite`.

#[path = "../../../../tests/support/harness.rs"]
mod harness;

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
mod iterator_effects_differential;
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
mod websocket_runtime;

#[cfg(feature = "test-support")]
#[path = "../support/t109.rs"]
pub(crate) mod t109;
