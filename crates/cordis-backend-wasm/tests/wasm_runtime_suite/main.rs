//! Consolidated integration test suite.

#[path = "../../../../tests/support/harness.rs"]
mod harness;

mod joint_resource_quota;
mod wasm_component_executor;
mod wasm_hibernation_and_rehydrate_invariants;
mod wasm_quotas_and_circuit_breaker;
mod wasm_wasi_permissions;
