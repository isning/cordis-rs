//! Consolidated integration test suite `wasm_prototype_suite`.

#[path = "../../../../tests/support/harness.rs"]
mod harness;

#[path = "../support/mod.rs"]
mod support;

mod component_lifecycle;
mod component_loader;
pub mod portable_event_matrix;
pub mod portable_event_wasm;
pub mod portable_matrix;
pub mod portable_wasm;
mod portable_wasm_provider;
mod shared_engine_store;
pub mod rust_wasm_bidirectional;
pub mod v8_wasm_bidirectional;
mod trusted_profile;
mod wasi_host_passthrough;

#[path = "../support/component_import_graph.rs"]
pub(crate) mod component_import_graph;
