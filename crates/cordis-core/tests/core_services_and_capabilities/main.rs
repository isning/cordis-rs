//! Consolidated integration test suite `core_services_and_capabilities`.

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;
#[path = "../common/mod.rs"]
pub(crate) mod common;

mod configuration;
mod context;
mod context_equivalence;
mod logger;
mod portable_descriptor_and_wire_prefix_invariants;
mod registry_group_drop;
mod registry_removal;
mod runtime_observation_delivery;
mod runtime_snapshot;
mod service_convergence_owner;
mod service_v3;
