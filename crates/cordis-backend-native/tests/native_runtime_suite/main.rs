//! Consolidated integration test suite.

#[path = "../../../../tests/support/fixtures.rs"]
pub(crate) mod fixtures;

#[path = "../../../../tests/support/harness.rs"]
mod harness;

mod native_lease_unload_invariants;
mod shared_runtime_store_invariants;
mod stabby_executor_lifecycle;
mod stabby_service_event_interop;
mod stage_policy_direct_immutable_invariants;
