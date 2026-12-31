//! Consolidated integration test suite `core_experimental_foreign`.

#![cfg(feature = "experimental-foreign")]

#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;
#[path = "../common/mod.rs"]
pub(crate) mod common;

mod effect_group;
mod perf_contracts;
mod sync_dispatch;
mod cleanup_failures;
mod dynamic_service_occurrence;
mod multi_lane_service_invariants;
mod portable_wire_frame_invariants;
