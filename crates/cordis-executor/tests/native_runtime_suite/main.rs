//! Consolidated integration test suite.
#![cfg(feature = "experimental-foreign")]

#[path = "../../../../tests/support/fixtures.rs"]
pub(crate) mod fixtures;

#[path = "../../../../tests/support/harness.rs"]
mod harness;

mod c_abi_and_core_wasm;
mod cross_backend_contract_invariants;
mod native_lease_unload_invariants;
mod shared_runtime_store_invariants;
mod stabby_executor_lifecycle;
mod stabby_service_event_interop;
#[cfg(not(target_arch = "wasm32"))]
mod stage_policy_direct_immutable_invariants;
