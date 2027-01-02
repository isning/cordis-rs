//! Consolidated integration test suite `core_internal_api`.

#![cfg(feature = "internal-api")]

#[path = "../common/mod.rs"]
pub(crate) mod common;
#[path = "../../../../tests/support/harness.rs"]
pub(crate) mod harness;

#[path = "../support/race_barrier.rs"]
pub(crate) mod race_barrier;

mod foreign_context_derivation_invariants;
mod generation_races;
mod mixin_store;
mod runtime_binding;
mod spawn_outcomes;
