//! Consolidated integration test suite `core_experimental_foreign`.

#![cfg(feature = "experimental-foreign")]

#[path = "../common/mod.rs"]
pub(crate) mod common;
#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

mod cleanup_failures;
mod dynamic_service_occurrence;
mod effect_group;
mod multi_lane_service_invariants;
mod perf_contracts;
mod portable_wire_frame_invariants;
mod sync_dispatch;
