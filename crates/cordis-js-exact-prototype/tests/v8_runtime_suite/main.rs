//! Consolidated integration test suite `v8_runtime_suite`.

#[path = "../../../../tests/support/harness.rs"]
mod harness;

mod webcrypto_runtime;
mod environment_profile;
mod filesystem_runtime;
mod http_runtime;
mod loader_guest_config;
mod node_profile;
mod package_graph_runtime;
pub mod portable_event_v8;
mod portable_v8;
mod portable_v8_provider;
pub mod rust_provider_v8_consumer;
pub mod v8_provider_rust_consumer;
mod actor_performance;
mod v8_park_lifecycle;
mod v8_isolation_and_handles;

#[path = "../support/runtime_packages.rs"]
pub(crate) mod runtime_packages;
