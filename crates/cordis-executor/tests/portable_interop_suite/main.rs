//! Consolidated integration test suite.
#![cfg(feature = "experimental-foreign")]

#[path = "../../../../tests/support/harness.rs"]
mod harness;
#[path = "../support/mod.rs"]
mod support;

mod async_cancel_panic;
mod dual_lane_contracts;
mod executor_stream_and_lane_invariants;
mod failure_rollback;
mod foreign_plugin;
mod generation_handles;
mod late_service_cleanup;
mod pending_convergence;
mod portable_capability_native;
pub mod portable_event;
mod portable_event_registration;
mod portable_native;
mod portable_service;
mod post_delivery_cancellation;
mod pre_delivery_cancellation;

#[path = "../support/residency.rs"]
pub(crate) mod residency;
