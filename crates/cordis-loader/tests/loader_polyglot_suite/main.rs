//! Consolidated integration test suite `loader_polyglot_suite`.

#![cfg(feature = "polyglot-routing")]

#[path = "../../../../tests/support/fixtures.rs"]
pub(crate) mod fixtures;
#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

mod dynamic_hot_reload;
mod host_permissions_and_bundles;
mod hot_reload_drain;
mod hot_reload_rollback_invariants;
mod permissions_host_persistence;
mod polyglot_conformance_matrix;
