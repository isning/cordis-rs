//! Consolidated integration test suite `loader_polyglot_suite`.

#![cfg(feature = "polyglot-routing")]

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

mod backend_routing;
mod hot_reload_mock;
mod mock_backends;
mod permissions_host_persistence;
